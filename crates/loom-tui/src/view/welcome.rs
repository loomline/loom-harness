//! Empty-state welcome region renderer.
//!
//! Renders a host-supplied [`WelcomeSpec`] inside the transcript viewport
//! when the session has no transcript rows. Adapts gracefully between a wide
//! layout (logo + status card + hints) and a compact fallback for narrow or
//! short terminals, and respects `NO_COLOR`.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::term::ColorDepth;
use crate::theme::{Theme, adapt_color};
use crate::welcome::{WelcomeCardLine, WelcomeSpec, WelcomeTone};
use crate::width::{display_width, truncate_with_ellipsis};

use super::chrome::framed_box;
use super::format::{sanitize_inline, spans_width};

const WIDE_MIN_WIDTH: u16 = 60;
const WIDE_MIN_HEIGHT: u16 = 18;
const SIDE_BY_SIDE_MIN_WIDTH: usize = 68;
const CARD_MAX_WIDTH: usize = 68;

/// Whether `state` has no conversation cells yet (startup notices do not count
/// as conversation content, so resource warnings never hide the welcome view).
pub(crate) fn should_show_welcome(state: &crate::app::AppState) -> bool {
    state.welcome.is_some()
        && !state
            .transcript
            .cells()
            .iter()
            .any(|cell| !matches!(cell.kind, crate::transcript::CellKind::Notice { .. }))
}

/// Compose the welcome region lines fitted into `area`, vertically centered.
///
/// When `use_image` is true and `spec.logo_image` is present in wide layout,
/// reserves blank cells for the inline PNG and returns its absolute
/// `(x, y, cols, rows)` placement for the terminal session to emit.
pub(crate) type ImagePlacement = (u16, u16, u16, u16);
type RelImagePlacement = (usize, usize, u16, u16);

pub(crate) fn compose_welcome_with_image(
    spec: &WelcomeSpec,
    area: Rect,
    theme: &Theme,
    use_color: bool,
    use_image: bool,
) -> (Vec<Line<'static>>, Option<ImagePlacement>) {
    if area.width == 0 || area.height == 0 {
        return (Vec::new(), None);
    }
    let width = area.width as usize;
    let height = area.height as usize;

    let (content, rel_placement) = if area.width >= WIDE_MIN_WIDTH && area.height >= WIDE_MIN_HEIGHT
    {
        build_wide_lines_with_image(spec, width, theme, use_color, use_image)
    } else {
        (build_compact_lines(spec, width, theme), None)
    };
    let visible = if content.len() > height {
        content[..height].to_vec()
    } else {
        content
    };
    let top_pad = height.saturating_sub(visible.len()) / 2;
    let mut out = Vec::with_capacity(height);
    for _ in 0..top_pad {
        out.push(Line::default());
    }
    out.extend(visible);
    let abs_placement = rel_placement.and_then(|(rx, ry, cols, rows)| {
        let abs_y = area.y.saturating_add((top_pad + ry) as u16);
        let abs_x = area.x.saturating_add(rx as u16);
        if abs_y.saturating_add(rows) <= area.y.saturating_add(area.height) {
            Some((abs_x, abs_y, cols, rows))
        } else {
            None
        }
    });
    (out, abs_placement)
}

/// Compose the welcome region lines fitted into `area`, vertically centered.
#[cfg(test)]
pub(crate) fn compose_welcome(
    spec: &WelcomeSpec,
    area: Rect,
    theme: &Theme,
    use_color: bool,
) -> Vec<Line<'static>> {
    compose_welcome_with_image(spec, area, theme, use_color, false).0
}

/// Compose the welcome block without vertical centering padding (for inline mode).
pub(crate) fn compose_welcome_block(
    spec: &WelcomeSpec,
    width: usize,
    height: usize,
    theme: &Theme,
    use_color: bool,
) -> Vec<Line<'static>> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let content = if width as u16 >= WIDE_MIN_WIDTH && height as u16 >= WIDE_MIN_HEIGHT {
        build_wide_lines(spec, width, theme, use_color)
    } else {
        build_compact_lines(spec, width, theme)
    };
    if content.len() > height {
        content[..height].to_vec()
    } else {
        content
    }
}

/// Detect whether color logo rendering should be enabled for the current process.
pub(crate) fn env_allows_color() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
}

fn build_compact_lines(spec: &WelcomeSpec, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let heading = spec
        .brand_label
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|brand| {
            format!(
                "{}  {}",
                sanitize_inline(brand),
                sanitize_inline(&spec.title)
            )
        })
        .unwrap_or_else(|| sanitize_inline(&spec.title));
    lines.push(center_line(
        Line::from(Span::styled(
            truncate_with_ellipsis(&heading, width),
            theme.accent,
        )),
        width,
    ));

    let hint = spec
        .compact_hint
        .as_deref()
        .or(spec.tagline.as_deref())
        .map(sanitize_inline);
    if let Some(hint) = hint
        && !hint.is_empty()
    {
        lines.push(center_line(
            Line::from(Span::styled(
                truncate_with_ellipsis(&hint, width),
                theme.dim,
            )),
            width,
        ));
    }
    lines
}

fn build_wide_lines(
    spec: &WelcomeSpec,
    width: usize,
    theme: &Theme,
    use_color: bool,
) -> Vec<Line<'static>> {
    build_wide_lines_with_image(spec, width, theme, use_color, false).0
}

fn build_wide_lines_with_image(
    spec: &WelcomeSpec,
    width: usize,
    theme: &Theme,
    use_color: bool,
    use_image: bool,
) -> (Vec<Line<'static>>, Option<RelImagePlacement>) {
    let content_width = width.saturating_sub(4).min(CARD_MAX_WIDTH);
    let left_pad = width.saturating_sub(content_width) / 2;
    let indent = " ".repeat(left_pad);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let image_spec = use_image.then_some(spec.logo_image.as_ref()).flatten();
    let logo_lines = if let Some(img) = image_spec {
        vec![Line::from(Span::raw(" ".repeat(img.cols as usize))); img.rows as usize]
    } else {
        let depth = if use_color {
            theme.color_depth
        } else {
            ColorDepth::None
        };
        render_logo_lines(spec, depth)
    };
    let mut placement: Option<(usize, usize, u16, u16)> =
        image_spec.map(|img| (left_pad, 0, img.cols, img.rows));

    let title_text = sanitize_inline(&spec.title);
    let tagline_text = spec.tagline.as_deref().map(sanitize_inline);
    if !logo_lines.is_empty() && width >= SIDE_BY_SIDE_MIN_WIDTH {
        let logo_w = logo_lines
            .iter()
            .map(|l| spans_width(&l.spans))
            .max()
            .unwrap_or(0);
        let gap = 3usize;
        let text_rows = if tagline_text.is_some() { 2 } else { 1 };
        let title_start = logo_lines.len().saturating_sub(text_rows) / 2;
        for (idx, logo_line) in logo_lines.iter().enumerate() {
            let mut spans = vec![Span::raw(indent.clone())];
            spans.extend(logo_line.spans.clone());
            let pad = logo_w.saturating_sub(spans_width(&logo_line.spans));
            if pad > 0 {
                spans.push(Span::raw(" ".repeat(pad)));
            }
            if idx == title_start {
                spans.push(Span::raw(" ".repeat(gap)));
                spans.push(Span::styled(title_text.clone(), theme.accent));
            } else if idx == title_start + 1
                && let Some(tag) = &tagline_text
            {
                spans.push(Span::raw(" ".repeat(gap)));
                spans.push(Span::styled(
                    truncate_with_ellipsis(tag, content_width.saturating_sub(logo_w + gap)),
                    theme.dim,
                ));
            }
            lines.push(Line::from(spans));
        }
    } else {
        for logo_line in logo_lines {
            let mut spans = vec![Span::raw(indent.clone())];
            spans.extend(logo_line.spans);
            lines.push(Line::from(spans));
        }
        if !spec.logo_color.is_empty() || !spec.logo_plain.is_empty() || image_spec.is_some() {
            lines.push(Line::default());
        }
        if let Some(p) = placement.as_mut() {
            p.1 = 0;
        }
        lines.push(Line::from(vec![
            Span::raw(indent.clone()),
            Span::styled(title_text, theme.accent),
        ]));
        if let Some(tag) = tagline_text {
            lines.push(Line::from(vec![
                Span::raw(indent.clone()),
                Span::styled(truncate_with_ellipsis(&tag, content_width), theme.dim),
            ]));
        }
    }
    if logo_lines_empty_check(&lines) {
        placement = None;
    }

    if !spec.card_lines.is_empty() && content_width >= 10 {
        lines.push(Line::default());
        let card_height = (spec.card_lines.len() + 2) as u16;
        let card_rect = Rect::new(0, 0, content_width as u16, card_height);
        let title_line = spec.card_title.as_deref().and_then(|raw| {
            let trimmed = sanitize_inline(raw);
            if trimmed.is_empty() {
                None
            } else {
                Some(Line::from(vec![
                    Span::styled("─ ", theme.border),
                    Span::styled(trimmed, theme.accent),
                    Span::styled(" ", theme.border),
                ]))
            }
        });
        let card_inner_width = content_width.saturating_sub(4);
        let label_width = spec
            .card_lines
            .iter()
            .filter_map(|row| row.label.as_deref())
            .map(|l| display_width(&sanitize_inline(l)))
            .max()
            .unwrap_or(0);
        let inner_lines: Vec<Line<'static>> = spec
            .card_lines
            .iter()
            .map(|row| format_card_line(row, label_width, card_inner_width, theme))
            .collect();
        for box_line in framed_box(card_rect, title_line.as_ref(), theme.border, &inner_lines) {
            let mut spans = vec![Span::raw(indent.clone())];
            spans.extend(box_line.spans);
            lines.push(Line::from(spans));
        }
    }

    if !spec.examples.is_empty() || !spec.shortcuts.is_empty() {
        lines.push(Line::default());
        if let Some(heading) = spec.shortcuts_title.as_deref() {
            let clean = sanitize_inline(heading);
            if !clean.is_empty() {
                lines.push(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled(truncate_with_ellipsis(&clean, content_width), theme.dim),
                ]));
            }
        }
        for (idx, example) in spec.examples.iter().enumerate() {
            let clean = sanitize_inline(example);
            let text = format!("  {}. {}", idx + 1, clean);
            lines.push(Line::from(vec![
                Span::raw(indent.clone()),
                Span::styled(truncate_with_ellipsis(&text, content_width), theme.base),
            ]));
        }
        let key_w = spec
            .shortcuts
            .iter()
            .map(|s| display_width(&sanitize_inline(&s.key)))
            .max()
            .unwrap_or(0);
        for shortcut in &spec.shortcuts {
            let key = sanitize_inline(&shortcut.key);
            let desc = sanitize_inline(&shortcut.description);
            let pad = key_w.saturating_sub(display_width(&key));
            let remaining = content_width.saturating_sub(2 + key_w + 3);
            lines.push(Line::from(vec![
                Span::raw(format!("{indent}  ")),
                Span::styled(key, theme.accent),
                Span::raw(" ".repeat(pad + 3)),
                Span::styled(truncate_with_ellipsis(&desc, remaining), theme.dim),
            ]));
        }
    }

    (lines, placement)
}

fn logo_lines_empty_check(lines: &[Line<'static>]) -> bool {
    lines.is_empty()
}

fn render_logo_lines(spec: &WelcomeSpec, color_depth: ColorDepth) -> Vec<Line<'static>> {
    if color_depth != ColorDepth::None && !spec.logo_color.is_empty() {
        spec.logo_color
            .iter()
            .map(|row| {
                let spans: Vec<Span<'static>> = row
                    .iter()
                    .map(|span| {
                        let mut style = Style::default();
                        if let Some((r, g, b)) = span.fg {
                            style = style.fg(adapt_color(Color::Rgb(r, g, b), color_depth));
                        }
                        if let Some((r, g, b)) = span.bg {
                            style = style.bg(adapt_color(Color::Rgb(r, g, b), color_depth));
                        }
                        if span.bold {
                            style = style.add_modifier(Modifier::BOLD);
                        }
                        Span::styled(span.text.clone(), style)
                    })
                    .collect();
                Line::from(spans)
            })
            .collect()
    } else if !spec.logo_plain.is_empty() {
        spec.logo_plain
            .iter()
            .map(|row| Line::from(Span::raw(row.clone())))
            .collect()
    } else {
        Vec::new()
    }
}

fn format_card_line(
    row: &WelcomeCardLine,
    label_width: usize,
    inner_width: usize,
    theme: &Theme,
) -> Line<'static> {
    let value_style = match row.tone {
        WelcomeTone::Normal => theme.base,
        WelcomeTone::Dim => theme.dim,
        WelcomeTone::Accent => theme.accent,
        WelcomeTone::Success => theme.success,
        WelcomeTone::Warning => theme.warning,
        WelcomeTone::Error => theme.error,
    };
    let value = sanitize_inline(&row.value);
    match row.label.as_deref() {
        Some(raw_label) => {
            let label = sanitize_inline(raw_label);
            let pad = label_width.saturating_sub(display_width(&label));
            let prefix_width = label_width.saturating_add(2);
            let value_budget = inner_width.saturating_sub(prefix_width);
            Line::from(vec![
                Span::styled(format!("{label}:"), theme.dim),
                Span::raw(" ".repeat(pad + 1)),
                Span::styled(truncate_with_ellipsis(&value, value_budget), value_style),
            ])
        }
        None => Line::from(Span::styled(
            truncate_with_ellipsis(&value, inner_width),
            value_style,
        )),
    }
}

fn center_line(line: Line<'static>, width: usize) -> Line<'static> {
    let line_w = spans_width(&line.spans);
    let pad = width.saturating_sub(line_w) / 2;
    if pad == 0 {
        return line;
    }
    let mut spans = Vec::with_capacity(line.spans.len() + 1);
    spans.push(Span::raw(" ".repeat(pad)));
    spans.extend(line.spans);
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::welcome::{WelcomeLogoSpan, WelcomeShortcut};

    fn sample_spec() -> WelcomeSpec {
        WelcomeSpec::new("sample-app  v0.1.0")
            .with_brand_label("◆ sample")
            .with_tagline("Generic host welcome view")
            .with_logo_color(vec![vec![WelcomeLogoSpan::new(
                "▀▀",
                Some((56, 189, 248)),
                Some((30, 27, 75)),
            )]])
            .with_logo_plain(vec!["[S]".to_string()])
            .with_card_title("Workspace")
            .with_card_lines(vec![
                WelcomeCardLine::labeled("Model", "test-model", WelcomeTone::Success),
                WelcomeCardLine::labeled("Project", "untrusted", WelcomeTone::Warning),
            ])
            .with_shortcuts_title("Try asking or type / for commands:")
            .with_examples(vec!["Summarize the project".to_string()])
            .with_shortcuts(vec![
                WelcomeShortcut::new("/init", "Initialize project"),
                WelcomeShortcut::new("/setup", "Configure provider"),
            ])
            .with_compact_hint("Type /setup to configure")
    }

    fn text_of(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn wide_welcome_renders_color_logo_card_and_shortcuts() {
        let lines = compose_welcome(
            &sample_spec(),
            Rect::new(0, 0, 80, 24),
            &Theme::dark(),
            true,
        );
        let text = text_of(&lines);
        assert!(text.contains("▀▀"));
        assert!(text.contains("sample-app  v0.1.0"));
        assert!(text.contains("Workspace"));
        assert!(text.contains("test-model"));
        assert!(text.contains("/init"));
        assert!(text.contains("Summarize the project"));
    }

    #[test]
    fn no_color_falls_back_to_plain_logo() {
        let lines = compose_welcome(
            &sample_spec(),
            Rect::new(0, 0, 80, 24),
            &Theme::dark(),
            false,
        );
        let text = text_of(&lines);
        assert!(text.contains("[S]"));
        assert!(!text.contains("▀▀"));
    }

    #[test]
    fn plain_theme_strips_welcome_colors_and_logo_even_when_use_color_is_true() {
        let lines = compose_welcome(
            &sample_spec(),
            Rect::new(0, 0, 80, 24),
            &Theme::plain(),
            true,
        );
        let text = text_of(&lines);
        assert!(text.contains("[S]"));
        assert!(!text.contains("▀▀"));
        for line in &lines {
            for span in &line.spans {
                assert_eq!(span.style.fg, None);
                assert_eq!(span.style.bg, None);
            }
        }
    }

    #[test]
    fn compact_welcome_renders_title_and_hint_without_card() {
        let lines = compose_welcome(
            &sample_spec(),
            Rect::new(0, 0, 50, 12),
            &Theme::dark(),
            true,
        );
        let text = text_of(&lines);
        assert!(text.contains("◆ sample"));
        assert!(text.contains("Type /setup to configure"));
        assert!(!text.contains("Workspace"));
    }

    #[test]
    fn welcome_stays_visible_with_startup_notice_in_inline_and_fullscreen() {
        use loom_app_client::{Message, Snapshot, SnapshotMessage};

        let snapshot = Snapshot {
            session_id: "welcome-test".to_string(),
            log_epoch: 1,
            seq: 1,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: loom_app_client::SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: loom_app_client::SessionInfo::default(),
            messages: Vec::new(),
            history_cursor: None,
            pending_interactions: Vec::new(),
            pending_ui_prompt_count: 0,
            pending_extension_ui: Vec::new(),
            usage: None,
            extension_states: Vec::new(),
            ui_descriptors: Vec::new(),
            ui_render_descriptors: Vec::new(),
            ui_resources: Vec::new(),
            themes: Vec::new(),
            queued_inputs: Vec::new(),
            diagnostics: Vec::new(),
        };
        let mut state = crate::app::AppState::from_snapshot(&snapshot);
        state.set_welcome(Some(sample_spec()));
        state.transcript.push_notice(
            "resource warning: big skill",
            crate::transcript::NoticeLevel::Warning,
        );
        assert!(should_show_welcome(&state));

        let inline =
            crate::view::inline::compose_inline_live(&mut state, 0, false, 90, 30, &Theme::dark());
        let mut rendered = String::new();
        for y in 0..inline.buffer.area.height {
            for x in 0..inline.buffer.area.width {
                rendered.push_str(inline.buffer[(x, y)].symbol());
            }
            rendered.push('\n');
        }
        assert!(rendered.contains("sample-app  v0.1.0"));
        assert!(rendered.contains("Workspace"));
        assert!(rendered.contains("resource warning: big skill"));

        let scene =
            crate::view::scene::compose(&mut state, Rect::new(0, 0, 90, 30), &Theme::dark());
        assert!(scene.welcome.is_some());

        let with_user = Snapshot {
            messages: vec![SnapshotMessage {
                entry_id: None,
                message: Message::user("hello"),
            }],
            ..snapshot
        };
        let mut started = crate::app::AppState::from_snapshot(&with_user);
        started.set_welcome(Some(sample_spec()));
        assert!(!should_show_welcome(&started));
    }

    #[test]
    fn card_line_values_truncate_with_ellipsis_inside_frame() {
        let long_path = format!("/workspace/{}", "segment/".repeat(12));
        let spec = WelcomeSpec::new("app").with_card_lines(vec![WelcomeCardLine::labeled(
            "Path",
            long_path,
            WelcomeTone::Normal,
        )]);
        let lines = compose_welcome(&spec, Rect::new(0, 0, 64, 20), &Theme::dark(), false);
        let path_line = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .find(|line| line.contains("Path:"))
            .expect("path line");
        assert!(path_line.contains('…'), "expected ellipsis: {path_line:?}");
    }
}
