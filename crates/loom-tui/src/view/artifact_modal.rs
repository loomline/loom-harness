//! View builder for the generic named artifact index modal.

use loom_app_client::NamedArtifactEntry;
use ratatui::text::{Line, Span};

use crate::app::ArtifactModalState;
use crate::theme::Theme;
use crate::width::{truncate_with_ellipsis, wrap_text};

use super::composer::composer_window;
use super::format::sanitize_inline;
use super::modal::ModalView;

const HINTS_ARTIFACTS: &str =
    "↑/↓ select · Enter preview · PgUp/PgDn scroll · m more · y copy · r refresh · Esc";

fn is_markdown_entry(entry: Option<&NamedArtifactEntry>) -> bool {
    let Some(entry) = entry else {
        return false;
    };
    let media = entry.media_type.to_ascii_lowercase();
    if media == "text/markdown" || media == "text/x-markdown" {
        return true;
    }
    let name = entry.name.to_ascii_lowercase();
    name.ends_with(".md") || name.ends_with(".markdown")
}

fn code_language_for_entry(entry: Option<&NamedArtifactEntry>) -> Option<&'static str> {
    let entry = entry?;
    let name = entry.name.to_ascii_lowercase();
    let ext = name.rsplit('.').next().filter(|e| *e != name.as_str());
    if let Some(ext) = ext {
        let lang = match ext {
            "rs" => Some("rust"),
            "py" => Some("python"),
            "js" | "mjs" | "cjs" => Some("javascript"),
            "jsx" => Some("jsx"),
            "ts" | "mts" | "cts" => Some("typescript"),
            "tsx" => Some("tsx"),
            "json" => Some("json"),
            "toml" => Some("toml"),
            "yaml" | "yml" => Some("yaml"),
            "sh" | "bash" | "zsh" => Some("bash"),
            "sql" => Some("sql"),
            "go" => Some("go"),
            "java" => Some("java"),
            "c" | "h" => Some("c"),
            "cpp" | "cc" | "cxx" | "hpp" => Some("cpp"),
            "css" => Some("css"),
            "html" | "htm" => Some("html"),
            "xml" => Some("xml"),
            "lua" => Some("lua"),
            "rb" => Some("ruby"),
            _ => None,
        };
        if lang.is_some() {
            return lang;
        }
    }
    match entry.media_type.to_ascii_lowercase().as_str() {
        "application/json" => Some("json"),
        "text/x-rust" | "application/x-rust" => Some("rust"),
        "text/x-python" | "application/x-python" => Some("python"),
        "text/javascript" | "application/javascript" => Some("javascript"),
        "text/typescript" | "application/typescript" => Some("typescript"),
        "text/html" => Some("html"),
        "text/css" => Some("css"),
        "text/xml" | "application/xml" => Some("xml"),
        "application/yaml" | "text/yaml" => Some("yaml"),
        "application/toml" | "text/toml" => Some("toml"),
        "text/x-sh" | "application/x-sh" => Some("bash"),
        _ => None,
    }
}

fn render_artifact_preview_lines(
    entry: Option<&NamedArtifactEntry>,
    preview: &str,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let wrap_width = width.max(1);
    if is_markdown_entry(entry) {
        let rendered = crate::markdown::render_markdown(preview, wrap_width, theme);
        if !rendered.is_empty() {
            return rendered;
        }
    } else if let Some(lang) = code_language_for_entry(entry) {
        let highlighted = crate::highlight::highlight_code(preview, Some(lang), theme);
        let mut lines = Vec::new();
        for line in highlighted {
            lines.extend(crate::width::wrap_line(line, wrap_width));
        }
        return lines;
    }
    let mut wrapped_lines = Vec::new();
    for raw in preview.lines() {
        for line in wrap_text(&sanitize_inline(raw), wrap_width) {
            wrapped_lines.push(Line::from(Span::styled(line, theme.base)));
        }
    }
    wrapped_lines
}

pub(crate) fn artifact_modal_view(
    state: &ArtifactModalState,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> (ModalView, Option<(usize, usize)>) {
    let title = match state.scope_id.as_deref() {
        Some(scope) => format!("Artifacts: {}", sanitize_inline(scope)),
        None => "Artifacts".to_string(),
    };
    let mut lines = Vec::new();
    if let Some(error) = state.error.as_deref() {
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&format!("error: {}", sanitize_inline(error)), width),
            theme.error,
        )));
    }
    if state.artifacts.is_empty() {
        let msg = if state.loading {
            "Loading artifacts…"
        } else {
            "No artifacts"
        };
        lines.push(Line::from(Span::styled(msg, theme.dim)));
        lines.truncate(body_cap);
        return (
            ModalView {
                title,
                lines,
                hints: HINTS_ARTIFACTS,
                cursor: None,
            },
            None,
        );
    }

    let remaining = body_cap.saturating_sub(lines.len());
    let list_budget = if remaining >= 6 {
        (remaining / 2).max(2)
    } else {
        remaining.max(1)
    };
    let selected = state.selected.min(state.artifacts.len().saturating_sub(1));
    let (offset, visible) = composer_window(state.artifacts.len(), selected, list_budget);
    for (idx, entry) in state
        .artifacts
        .iter()
        .enumerate()
        .skip(offset)
        .take(visible)
    {
        let is_selected = idx == selected;
        let marker = if is_selected { "› " } else { "  " };
        let author = entry
            .author
            .as_deref()
            .map(|a| format!(" · {}", sanitize_inline(a)))
            .unwrap_or_default();
        let row = format!(
            "{marker}{} · {} · v{}{author} · {}B",
            sanitize_inline(&entry.name),
            sanitize_inline(&entry.kind),
            entry.version,
            entry.byte_len
        );
        let style = if is_selected {
            theme.selection
        } else {
            theme.base
        };
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&row, width),
            style,
        )));
    }

    let mut scroll_sync = None;
    let preview_budget = body_cap.saturating_sub(lines.len());
    if preview_budget >= 2 {
        lines.push(Line::from(Span::styled(
            "─".repeat(width.min(60)),
            theme.border,
        )));
        let content_budget = preview_budget - 1;
        if let Some(preview) = state.preview.as_deref() {
            let mut rendered =
                render_artifact_preview_lines(state.artifacts.get(selected), preview, width, theme);
            if state.preview_loading {
                rendered.push(Line::from(Span::styled("Loading more…", theme.dim)));
            } else if state.preview_next_offset.is_some() {
                rendered.push(Line::from(Span::styled(
                    "[more available — press m]",
                    theme.dim,
                )));
            } else if state.preview_truncated {
                rendered.push(Line::from(Span::styled("[preview truncated]", theme.dim)));
            }
            let total = rendered.len();
            let max_scroll = total.saturating_sub(content_budget);
            let start = state.preview_scroll.min(max_scroll);
            scroll_sync = Some((start, total));
            lines.extend(rendered.into_iter().skip(start).take(content_budget));
        } else if state.preview_loading {
            lines.push(Line::from(Span::styled("Loading preview…", theme.dim)));
        } else {
            lines.push(Line::from(Span::styled(
                "Press Enter to load preview",
                theme.dim,
            )));
        }
    }

    lines.truncate(body_cap);
    (
        ModalView {
            title,
            lines,
            hints: HINTS_ARTIFACTS,
            cursor: None,
        },
        scroll_sync,
    )
}
