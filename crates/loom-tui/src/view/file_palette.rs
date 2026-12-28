//! Unified `@` mention popup (triggers + workspace files) anchored above the composer.

use loom_app_client::TriggerItem;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::mentions::{MentionEntry, MentionRow};
use crate::theme::Theme;

use super::chrome::{box_inner, framed_box};
use super::composer::composer_window;
use super::format::{sanitize_inline, spans_width, truncate_spans};
use super::palette::palette_rect;
use super::subsessions::map_semantic_color;

/// Rows needed by the unified `@` mention popup for inline layout reservation.
pub(crate) fn popup_rows(state: &AppState) -> usize {
    let (rows, _) = state
        .triggers
        .flattened(state.file_search.query(), state.file_search.matches());
    let has_trigger_rows = rows.iter().any(|row| {
        matches!(
            row,
            MentionRow::Item {
                entry: MentionEntry::Trigger(_),
                ..
            }
        )
    });
    if has_trigger_rows {
        rows.len().max(1)
    } else {
        state.file_search.matches().len().max(1)
    }
}

/// Compose the unified `@` mention popup over the bottom of the transcript area.
///
/// When host-supplied triggers are present, renders grouped sections
/// (Subsessions, Profiles, Files). When only file matches exist, keeps the
/// compact `"Files"` layout unchanged.
pub(crate) fn compose_file_palette(
    area: Rect,
    transcript: Rect,
    state: &AppState,
    theme: &Theme,
) -> Option<super::palette::PaletteScene> {
    if !state.file_search.is_open() {
        return None;
    }
    let query = state.file_search.query();
    let files = state.file_search.matches();
    let has_triggers = !state.triggers.groups().is_empty();
    let (rows, total_items) = state.triggers.flattened(query, files);
    let has_trigger_rows = rows.iter().any(|row| {
        matches!(
            row,
            MentionRow::Item {
                entry: MentionEntry::Trigger(_),
                ..
            }
        )
    });

    let desired_rows = if has_trigger_rows {
        rows.len().max(1)
    } else {
        files.len().max(1)
    };
    let rect = palette_rect(area, transcript, desired_rows)?;
    let inner = box_inner(rect);
    let mut inner_lines = Vec::new();
    if inner.width > 0 && inner.height > 0 {
        let inner_width = inner.width as usize;
        if let Some(error) = state.file_search.error()
            && !has_trigger_rows
        {
            inner_lines.push(message_line(error, theme.error, inner_width));
        } else if has_trigger_rows {
            let selected = state
                .triggers
                .selected_index()
                .min(total_items.saturating_sub(1));
            let selected_row = rows
                .iter()
                .position(|row| matches!(row, MentionRow::Item { index, .. } if *index == selected))
                .unwrap_or(0);
            let (offset, visible) =
                composer_window(rows.len(), selected_row, inner.height as usize);
            inner_lines.reserve(visible);
            for row in rows.iter().skip(offset).take(visible) {
                match row {
                    MentionRow::Header(title) => {
                        inner_lines.push(header_line(title, inner_width, theme));
                    }
                    MentionRow::Item { index, entry } => match entry {
                        MentionEntry::Trigger(item) => {
                            inner_lines.push(trigger_line(
                                item,
                                *index == selected,
                                inner_width,
                                theme,
                            ));
                        }
                        MentionEntry::File(found) => {
                            inner_lines.push(match_line(
                                found,
                                *index == selected,
                                inner_width,
                                theme,
                            ));
                        }
                    },
                }
            }
        } else if query.is_empty() {
            let prompt = if has_triggers {
                "Type a mention or file name after @"
            } else {
                "Type a file name after @"
            };
            inner_lines.push(message_line(prompt, theme.dim, inner_width));
        } else if files.is_empty() && state.file_search.is_searching() {
            inner_lines.push(message_line("Searching files…", theme.dim, inner_width));
        } else if files.is_empty() {
            inner_lines.push(message_line("No matching files", theme.dim, inner_width));
        } else {
            let selected = state
                .file_search
                .selected_index()
                .min(files.len().saturating_sub(1));
            let (offset, visible) = composer_window(files.len(), selected, inner.height as usize);
            inner_lines.reserve(visible);
            for (index, found) in files.iter().enumerate().skip(offset).take(visible) {
                inner_lines.push(match_line(found, index == selected, inner_width, theme));
            }
        }
    }

    let title_label = if has_trigger_rows {
        "Mentions"
    } else {
        "Files"
    };
    let title = if state.file_search.is_truncated() {
        Line::from(vec![
            Span::styled(title_label, theme.accent),
            Span::styled(" (truncated)", theme.warning),
        ])
    } else {
        Line::from(Span::styled(title_label, theme.accent))
    };
    let lines = framed_box(rect, Some(&title), theme.border, &inner_lines);
    Some(super::palette::PaletteScene { area: rect, lines })
}

fn header_line(title: &str, width: usize, theme: &Theme) -> Line<'static> {
    let label = format!("── {} ──", sanitize_inline(title));
    Line::from(truncate_spans(&[Span::styled(label, theme.dim)], width))
}

fn message_line(text: &str, style: Style, width: usize) -> Line<'static> {
    let cleaned = sanitize_inline(text);
    Line::from(truncate_spans(&[Span::styled(cleaned, style)], width))
}

fn trigger_line(item: &TriggerItem, selected: bool, width: usize, theme: &Theme) -> Line<'static> {
    let base_style = if selected {
        theme.selection
    } else {
        theme.base
    };
    let marker_style = if selected { theme.selection } else { theme.dim };
    let accent = if selected {
        theme.selection
    } else {
        map_semantic_color(item.color.as_deref(), theme)
    };
    let mut spans = vec![
        Span::styled(if selected { "› " } else { "  " }, marker_style),
        Span::styled("● ", accent),
        Span::styled(sanitize_inline(&item.label), base_style),
    ];
    if let Some(disambig) = item.disambiguator.as_deref().filter(|d| !d.is_empty()) {
        spans.push(Span::styled(
            format!(" ({})", sanitize_inline(disambig)),
            if selected { theme.selection } else { theme.dim },
        ));
    }
    let desc = sanitize_inline(&item.description);
    if !desc.trim().is_empty() {
        spans.push(Span::styled(
            format!("  {}", desc.trim()),
            if selected { theme.selection } else { theme.dim },
        ));
    }
    let mut row = truncate_spans(&spans, width);
    if selected {
        let used = spans_width(&row);
        if used < width {
            row.push(Span::styled(" ".repeat(width - used), theme.selection));
        }
    }
    Line::from(row)
}

fn match_line(
    found: &loom_app_client::FileSearchMatch,
    selected: bool,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let marker_style = if selected { theme.selection } else { theme.dim };
    let mut spans = vec![Span::styled(
        if selected { "› " } else { "  " },
        marker_style,
    )];
    spans.extend(path_spans(found, selected, theme));
    let mut row = truncate_spans(&spans, width);
    if selected {
        let used = spans_width(&row);
        if used < width {
            row.push(Span::styled(" ".repeat(width - used), theme.selection));
        }
    }
    Line::from(row)
}

fn path_spans(
    found: &loom_app_client::FileSearchMatch,
    selected: bool,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let chars: Vec<char> = found.path.chars().collect();
    let mut marked = vec![false; chars.len()];
    for &index in &found.indices {
        if let Some(slot) = marked.get_mut(index) {
            *slot = true;
        }
    }
    let normal = if selected {
        theme.selection
    } else {
        theme.base
    };
    let highlighted = if selected {
        theme
            .selection
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else {
        theme.accent
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_marked = false;
    let mut in_csi = false;
    let mut in_osc = false;
    let mut osc_escape = false;
    let mut iter = chars.into_iter().zip(marked).peekable();
    while let Some((char, is_marked)) = iter.next() {
        if in_osc {
            if (osc_escape && char == '\\') || char == '\x07' {
                in_osc = false;
                osc_escape = false;
            } else {
                osc_escape = char == '\x1b';
            }
            continue;
        }
        if in_csi {
            if ('@'..='~').contains(&char) {
                in_csi = false;
            }
            continue;
        }
        if char == '\x1b' {
            match iter.peek().map(|(next, _)| *next) {
                Some('[') => {
                    let _ = iter.next();
                    in_csi = true;
                }
                Some(']') => {
                    let _ = iter.next();
                    in_osc = true;
                    osc_escape = false;
                }
                _ => {}
            }
            continue;
        }
        let mut buf = [0u8; 4];
        let cleaned = sanitize_inline(char.encode_utf8(&mut buf));
        if cleaned.is_empty() {
            continue;
        }
        if !run.is_empty() && is_marked != run_marked {
            let style = if run_marked { highlighted } else { normal };
            spans.push(Span::styled(std::mem::take(&mut run), style));
        }
        run_marked = is_marked;
        run.push_str(&cleaned);
    }
    if !run.is_empty() {
        let style = if run_marked { highlighted } else { normal };
        spans.push(Span::styled(run, style));
    }
    spans
}
