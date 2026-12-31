//! Categorized `/settings` modal view with live filter bar, highlighted value
//! badges, and selected-item description pane.

use ratatui::text::{Line, Span};

use crate::app::{SettingsModalState, SettingsSection, format_setting_value};
use crate::theme::Theme;
use crate::width::{display_width, sanitize_text, truncate_with_ellipsis, wrap_text};

use super::format::sanitize_inline;
use super::modal::{CursorSpec, ModalView};

const HINTS_SETTINGS: &str = "Enter/Space toggle · ↑↓ navigate · type to filter · Esc close";

pub(super) fn settings_modal_view(
    state: &SettingsModalState,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let title = "Settings".to_string();
    if body_cap == 0 {
        return ModalView {
            title,
            lines: Vec::new(),
            hints: HINTS_SETTINGS,
            cursor: None,
        };
    }

    let query = sanitize_inline(&state.filter.display_text());
    let filter_prefix = "Filter: ";
    let filter_line = if query.is_empty() {
        Line::from(vec![
            Span::styled(filter_prefix, theme.dim),
            Span::styled("type to filter...", theme.dim),
        ])
    } else {
        let max_q = width.saturating_sub(display_width(filter_prefix)).max(1);
        Line::from(vec![
            Span::styled(filter_prefix, theme.dim),
            Span::styled(truncate_with_ellipsis(&query, max_q), theme.base),
        ])
    };
    let cursor = Some(CursorSpec {
        row: 0,
        col: (display_width(filter_prefix) + display_width(&query)).min(width.saturating_sub(1)),
    });

    let mut lines = vec![filter_line];
    if body_cap == 1 {
        return ModalView {
            title,
            lines,
            hints: HINTS_SETTINGS,
            cursor,
        };
    }

    let remaining = body_cap.saturating_sub(1);
    let filtered = state.filtered_indices();
    if filtered.is_empty() {
        lines.push(Line::from(Span::styled("No matching settings.", theme.dim)));
        return ModalView {
            title,
            lines,
            hints: HINTS_SETTINGS,
            cursor,
        };
    }

    let detail_reserve = if remaining >= 6 {
        2
    } else if remaining >= 4 {
        1
    } else {
        0
    };
    let list_budget = remaining.saturating_sub(if detail_reserve > 0 {
        detail_reserve + 1
    } else {
        0
    });

    let mut rows: Vec<(Option<usize>, Line<'static>)> = Vec::new();
    let mut last_section: Option<SettingsSection> = None;
    for (visible_idx, &item_idx) in filtered.iter().enumerate() {
        let item = &state.items[item_idx];
        if last_section != Some(item.section) {
            rows.push((
                None,
                Line::from(Span::styled(
                    format!("── {} ──", item.section.title()),
                    theme.dim,
                )),
            ));
            last_section = Some(item.section);
        }
        let selected = visible_idx == state.selected;
        let pointer = if selected { "› " } else { "  " };
        let value_text = if item.read_only {
            format!("[{}]", sanitize_inline(&item.value))
        } else {
            format!("[{}]", format_setting_value(&item.value))
        };
        let label = sanitize_inline(item.label);
        let prefix_width = display_width(pointer) + display_width(&label) + 1;
        let value_width = display_width(&value_text);
        let gap = if width > prefix_width + value_width {
            " ".repeat(width - prefix_width - value_width)
        } else {
            " ".to_string()
        };
        let line = if selected {
            let full = format!("{pointer}{label}{gap}{value_text}");
            Line::from(Span::styled(
                truncate_with_ellipsis(&full, width.max(1)),
                theme.selection,
            ))
        } else {
            let badge_style = if item.read_only {
                theme.dim
            } else {
                theme.accent
            };
            if width >= prefix_width + value_width {
                Line::from(vec![
                    Span::styled(format!("{pointer}{label}{gap}"), theme.base),
                    Span::styled(value_text, badge_style),
                ])
            } else {
                let full = format!("{pointer}{label} {value_text}");
                Line::from(Span::styled(
                    truncate_with_ellipsis(&full, width.max(1)),
                    theme.base,
                ))
            }
        };
        rows.push((Some(visible_idx), line));
    }

    let selected_row = rows
        .iter()
        .position(|(idx, _)| *idx == Some(state.selected))
        .unwrap_or(0);
    let list_start = if list_budget == 0 || rows.len() <= list_budget {
        0
    } else {
        // Pull the section header into view when the selected item sits right after it.
        let anchor = if selected_row > 0 && rows[selected_row - 1].0.is_none() {
            selected_row - 1
        } else {
            selected_row
        };
        if anchor < state.scroll {
            anchor
        } else if selected_row >= state.scroll + list_budget {
            selected_row + 1 - list_budget
        } else {
            state.scroll.min(rows.len().saturating_sub(list_budget))
        }
    };

    lines.extend(
        rows.into_iter()
            .skip(list_start)
            .take(list_budget)
            .map(|(_, line)| line),
    );

    if detail_reserve > 0
        && let Some(item) = state.selected_item()
    {
        let sep = "─".repeat(width.clamp(1, 48));
        lines.push(Line::from(Span::styled(sep, theme.border)));
        let mut detail_text = sanitize_text(item.description);
        if !item.read_only && !item.options.is_empty() {
            let formatted_opts: Vec<String> = item
                .options
                .iter()
                .map(|opt| format_setting_value(opt))
                .collect();
            detail_text.push_str(&format!(" ({})", formatted_opts.join(" · ")));
        }
        for wrapped in wrap_text(&detail_text, width.max(1))
            .into_iter()
            .take(detail_reserve)
        {
            lines.push(Line::from(Span::styled(wrapped, theme.dim)));
        }
    }

    ModalView {
        title,
        lines,
        hints: HINTS_SETTINGS,
        cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Modal, SettingsModalState};
    use crate::theme::Theme;
    use crate::tool::ToolRendererRegistry;
    use crate::view::modal::{ModalRenderContext, compose_modal_with_quick_switch};
    use ratatui::layout::Rect;

    #[test]
    fn settings_modal_renders_sections_badges_filter_and_hints() {
        let state = SettingsModalState::new_with_defaults();
        let theme = Theme::dark();
        let view = settings_modal_view(&state, 72, 22, &theme);
        let rendered: String = view
            .lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(view.title, "Settings");
        assert_eq!(view.hints, HINTS_SETTINGS);
        assert!(rendered.contains("Filter:"));
        assert!(rendered.contains("── Appearance ──"));
        assert!(rendered.contains("── Markdown & Media ──"));
        assert!(rendered.contains("── Input ──"));
        assert!(rendered.contains("── Transcript ──"));
        assert!(rendered.contains("── Notifications ──"));
        assert!(rendered.contains("[Fullscreen]"));
        assert!(rendered.contains("[Auto]"));

        // Ensure compose_modal_with_quick_switch renders Modal::Settings cleanly.
        let modal = Modal::Settings(state);
        let renderers = ToolRendererRegistry::new();
        let scene = compose_modal_with_quick_switch(
            Rect::new(0, 0, 80, 24),
            &modal,
            ModalRenderContext {
                queue_position: None,
                approval_recorder: false,
                quick_switch_label: None,
                tool_renderers: &renderers,
                theme: &theme,
            },
        )
        .expect("settings modal scene");
        assert!(scene.cursor.is_some());
        assert!(!scene.lines.is_empty());
    }

    #[test]
    fn settings_modal_empty_filter_shows_placeholder() {
        let mut state = SettingsModalState::new_with_defaults();
        state.filter.set_text("zzzz-no-match");
        let theme = Theme::dark();
        let view = settings_modal_view(&state, 60, 10, &theme);
        let rendered: String = view
            .lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("No matching settings."));
    }
}
