mod app_support;
mod transcript_support;

use app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{ContentBlock, Message, Role};
use loom_app_client::{FileSearchMatch, FileSearchResult};
use loom_tui::app::modal_for_interaction;
use loom_tui::{
    Activity, AppState, AttachmentChip, FILE_SEARCH_DEBOUNCE_TICKS, OverlayKind, RpcOutcome, Scene,
    Theme, compose, display_width, render_frame,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use serde_json::json;

fn draw(state: &mut AppState, width: u16, height: u16, theme: &Theme) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render_frame(frame, state, theme))
        .expect("draw frame");
    terminal
}

fn paint_region(
    cells: &mut [Vec<char>],
    styles: &mut [Vec<Style>],
    area: Rect,
    base_style: Style,
    lines: &[Line<'static>],
) {
    for (row, line) in lines.iter().enumerate() {
        if row >= area.height as usize {
            break;
        }
        let y = area.y as usize + row;
        let mut x = area.x as usize;
        let line_style = base_style.patch(line.style);
        for span in &line.spans {
            let style = line_style.patch(span.style);
            for ch in span.content.chars() {
                if x >= (area.x + area.width) as usize {
                    break;
                }
                cells[y][x] = ch;
                styles[y][x] = style;
                x += 1;
            }
        }
    }
}

fn paint_scene(scene: &Scene) -> (Vec<String>, Vec<Vec<Style>>) {
    let width = scene.area.width as usize;
    let height = scene.area.height as usize;
    let mut cells = vec![vec![' '; width]; height];
    let mut styles = vec![vec![scene.base_style; width]; height];
    let base_style = scene.base_style;

    if let Some(region) = &scene.tab_bar {
        paint_region(
            &mut cells,
            &mut styles,
            region.area,
            base_style,
            &region.lines,
        );
    }
    let transcript_lines: Vec<Line<'static>> = scene
        .transcript
        .rows
        .iter()
        .cloned()
        .map(|row| row.line)
        .collect();
    paint_region(
        &mut cells,
        &mut styles,
        scene.transcript.area,
        base_style,
        &transcript_lines,
    );
    if let Some(panel) = &scene.side_panel {
        paint_region(
            &mut cells,
            &mut styles,
            panel.separator.area,
            base_style,
            &panel.separator.lines,
        );
        paint_region(
            &mut cells,
            &mut styles,
            panel.header.area,
            base_style,
            &panel.header.lines,
        );
        let panel_lines: Vec<Line<'static>> =
            panel.rows.iter().cloned().map(|row| row.line).collect();
        paint_region(
            &mut cells,
            &mut styles,
            panel.body,
            base_style,
            &panel_lines,
        );
    }
    for region in [&scene.attachments, &scene.composer, &scene.footer]
        .into_iter()
        .flatten()
    {
        paint_region(
            &mut cells,
            &mut styles,
            region.area,
            base_style,
            &region.lines,
        );
    }
    for overlay in &scene.overlays {
        if overlay.clear {
            for y in overlay.area.y as usize..(overlay.area.y + overlay.area.height) as usize {
                for x in overlay.area.x as usize..(overlay.area.x + overlay.area.width) as usize {
                    cells[y][x] = ' ';
                    styles[y][x] = Style::default();
                }
            }
        }
        paint_region(
            &mut cells,
            &mut styles,
            overlay.area,
            base_style,
            &overlay.lines,
        );
    }
    let lines = cells
        .into_iter()
        .map(|row| row.into_iter().collect())
        .collect();
    (lines, styles)
}

fn buffer_lines(buffer: &Buffer, width: u16, height: u16) -> Vec<String> {
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect()
}

fn assert_color_eq(expected: Option<Color>, actual: Color, what: &str, x: u16, y: u16) {
    let expected = expected.unwrap_or(Color::Reset);
    assert!(
        expected == actual,
        "{what} mismatch at ({x},{y}): expected {expected:?}, got {actual:?}"
    );
}

fn assert_scene_parity(state: &mut AppState, width: u16, height: u16) -> Scene {
    let theme = Theme::dark();
    let scene = compose(state, Rect::new(0, 0, width, height), &theme);
    let terminal = draw(state, width, height, &theme);
    let buffer = terminal.backend().buffer();
    let (scene_lines, scene_styles) = paint_scene(&scene);
    assert_eq!(
        scene_lines,
        buffer_lines(buffer, width, height),
        "scene text differs from ratatui frame"
    );
    for y in 0..height {
        for x in 0..width {
            let expected = scene_styles[y as usize][x as usize];
            let cell = &buffer[(x, y)];
            assert_color_eq(expected.fg, cell.fg, "fg", x, y);
            assert_color_eq(expected.bg, cell.bg, "bg", x, y);
            assert_eq!(
                expected.add_modifier, cell.modifier,
                "modifier mismatch at ({x},{y})"
            );
        }
    }
    let cursor = terminal.backend().cursor_position();
    match scene.cursor {
        Some(position) => {
            assert!(terminal.backend().cursor_visible());
            assert_eq!(cursor, position);
        }
        None => assert!(!terminal.backend().cursor_visible()),
    }
    scene
}

fn conversation_state() -> AppState {
    let snapshot = snapshot_with(vec![
        entry("u1", user_message("Fix the parser bug")),
        entry(
            "a1",
            Message::assistant(vec![
                ContentBlock::thinking("check the parser first"),
                ContentBlock::text("# Summary\n\n- **bold** plan\n- `code` step"),
            ]),
        ),
        entry(
            "t1",
            Message::assistant(vec![ContentBlock::tool_call(
                "call-1",
                "bash",
                json!({"command": "echo hi"}),
            )]),
        ),
        entry(
            "r1",
            Message::tool_results(vec![ContentBlock::tool_result(
                "call-1",
                Some("bash".to_string()),
                vec![ContentBlock::text("hi\nthere")],
                false,
            )]),
        ),
    ]);
    state_with(&snapshot)
}

#[test]
fn scene_parity_for_conversation() {
    let mut state = conversation_state();
    let scene = assert_scene_parity(&mut state, 80, 28);
    assert_eq!(scene.area, Rect::new(0, 0, 80, 28));
    assert_eq!(scene.base_style, Theme::dark().base);
    assert!(scene.attachments.is_none());
    assert!(scene.composer.is_some());
    assert!(scene.footer.is_some());
    assert!(scene.overlays.is_empty());
    assert!(!scene.transcript.rows.is_empty());
    assert!(scene.transcript.rows.len() <= scene.transcript.area.height as usize);
    assert_eq!(scene.transcript.area.y, scene.area.y);
    assert!(scene.transcript.rows.iter().all(|row| row.finalized));
    assert_eq!(
        scene.transcript.finalized_prefix_rows(),
        scene.transcript.rows.len()
    );
    assert_eq!(scene.transcript.first_live_row(), None);
}

#[test]
fn scene_parity_for_palette() {
    let mut state = new_state();
    type_text(&mut state, "/");
    assert!(state.palette.is_active());
    press(&mut state, key(KeyCode::Down));
    press(&mut state, key(KeyCode::Down));

    let scene = assert_scene_parity(&mut state, 80, 20);
    assert_eq!(scene.overlays.len(), 1);
    let palette = scene
        .overlay(OverlayKind::Palette)
        .expect("palette overlay");
    assert!(palette.clear);
    assert!(palette.area.x >= scene.transcript.area.x);
    assert!(palette.area.y >= scene.transcript.area.y);
    assert!(
        palette.area.y + palette.area.height
            <= scene.transcript.area.y + scene.transcript.area.height
    );
    assert_eq!(palette.lines.len(), palette.area.height as usize);
    // The palette leaves the composer cursor in place.
    let cursor = scene.cursor.expect("composer cursor");
    assert!(scene.composer.is_some_and(|composer| {
        cursor.x >= composer.area.x
            && cursor.x < composer.area.x + composer.area.width
            && cursor.y >= composer.area.y
            && cursor.y < composer.area.y + composer.area.height
    }));
}

#[test]
fn scene_parity_for_modal_and_overlay_order() {
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&approval("int-1")));
    press(&mut state, key(KeyCode::Right));

    let scene = assert_scene_parity(&mut state, 80, 24);
    assert_eq!(scene.overlays.len(), 1);
    let modal = scene.overlay(OverlayKind::Modal).expect("modal overlay");
    assert!(modal.clear);
    assert_eq!(modal.lines.len(), modal.area.height as usize);
    assert!(modal.area.x >= scene.area.x && modal.area.width > 0);
    assert!(modal.area.y >= scene.area.y && modal.area.height > 0);
    assert!(modal.area.x + modal.area.width <= scene.area.x + scene.area.width);
    assert!(modal.area.y + modal.area.height <= scene.area.y + scene.area.height);
    // Approval modal has no cursor and suppresses the composer cursor.
    assert_eq!(scene.cursor, None);

    // A modal suppresses the palette even when the slash palette is active.
    let mut both = new_state();
    type_text(&mut both, "/");
    assert!(both.palette.is_active());
    both.modals
        .push(modal_for_interaction(&user_input("int-2", "Question?")));
    let scene = assert_scene_parity(&mut both, 80, 20);
    let kinds: Vec<OverlayKind> = scene.overlays.iter().map(|overlay| overlay.kind).collect();
    assert_eq!(kinds, vec![OverlayKind::Modal]);
    assert!(scene.overlay(OverlayKind::Palette).is_none());
    let cursor = scene.cursor.expect("modal input cursor");
    let modal = scene.overlay(OverlayKind::Modal).unwrap();
    assert!(cursor.x >= modal.area.x && cursor.x < modal.area.x + modal.area.width);
    assert!(cursor.y >= modal.area.y && cursor.y < modal.area.y + modal.area.height);
}

#[test]
fn scene_parity_for_attachments_composer_and_footer() {
    let snapshot = snapshot_with(vec![
        entry("u1", user_message("first message")),
        entry("u2", user_message("second message")),
        entry("u3", user_message("third message")),
    ]);
    let mut state = state_with(&snapshot);
    state.transcript.scroll_top();
    for name in ["notes.txt", "diagram.png"] {
        state.attachments.push(AttachmentChip {
            attachment: attachment_ref(),
            name: name.to_string(),
        });
    }
    state
        .composer
        .set_text("first line\nsecond line\nthird line that wraps a bit");
    state.status_hint = Some("press Ctrl+C again to quit".to_string());
    state.activity = Activity::Working;
    state.spinner_tick = 2;

    let scene = assert_scene_parity(&mut state, 70, 18);
    let attachments = scene.attachments.expect("attachments region");
    assert_eq!(attachments.area.height, 1);
    assert_eq!(attachments.lines.len(), 1);
    let composer = scene.composer.expect("composer region");
    assert_eq!(composer.lines.len(), composer.area.height as usize);
    let footer = scene.footer.expect("footer region");
    assert_eq!(footer.area.height, 1);
    assert_eq!(footer.lines.len(), 1);
    assert_eq!(composer.area.y + composer.area.height, attachments.area.y);
    assert_eq!(attachments.area.y + attachments.area.height, footer.area.y);
    assert_eq!(
        footer.area.y + footer.area.height,
        scene.area.y + scene.area.height
    );
    let cursor = scene.cursor.expect("composer cursor");
    assert!(cursor.x >= composer.area.x && cursor.x < composer.area.x + composer.area.width);
    assert!(cursor.y >= composer.area.y && cursor.y < composer.area.y + composer.area.height);
}

#[test]
fn scene_rows_expose_finalized_prefix_and_live_boundary() {
    let snapshot = snapshot_with(vec![
        entry("u1", user_message("hello")),
        entry(
            "a1",
            Message::assistant(vec![
                ContentBlock::text("calling tool"),
                ContentBlock::tool_call("c1", "bash", json!({"command": "ls"})),
            ]),
        ),
        entry(
            "r1",
            Message::tool_results(vec![ContentBlock::tool_result(
                "c1",
                Some("bash".to_string()),
                vec![ContentBlock::text("ok")],
                false,
            )]),
        ),
    ]);
    let mut state = state_with(&snapshot);
    let theme = Theme::dark();
    let area = Rect::new(0, 0, 80, 60);

    let tool_id = state
        .transcript
        .cells()
        .iter()
        .find_map(|cell| match cell.kind() {
            loom_tui::CellKind::Tool { call_id, .. } if call_id == "c1" => Some(cell.id()),
            _ => None,
        })
        .expect("tool cell");
    assert!(state.transcript.cell(tool_id).unwrap().is_finalized());

    let scene = compose(&mut state, area, &theme);
    assert!(!scene.transcript.rows.is_empty());
    assert!(scene.transcript.rows.iter().all(|row| row.finalized));
    assert_eq!(
        scene.transcript.finalized_prefix_rows(),
        scene.transcript.rows.len()
    );
    assert_eq!(scene.transcript.first_live_row(), None);

    // Restarting the snapshot tool makes its cell live until tool_end.
    assert!(
        state
            .transcript
            .apply_event(&transcript_support::tool_start(
                "c1",
                "bash",
                json!({"command": "pwd"}),
            ))
    );
    assert_eq!(state.transcript.cell(tool_id).unwrap().id(), tool_id);
    assert!(!state.transcript.cell(tool_id).unwrap().is_finalized());
    let scene = compose(&mut state, area, &theme);
    let prefix = scene.transcript.finalized_prefix_rows();
    assert!(prefix < scene.transcript.rows.len());
    assert_eq!(scene.transcript.first_live_row(), Some(prefix));
    assert!(
        scene.transcript.rows[..prefix]
            .iter()
            .all(|row| row.finalized)
    );
    assert!(!scene.transcript.rows[prefix].finalized);
    assert!(
        scene
            .transcript
            .rows
            .iter()
            .any(|row| row.cell_id == Some(tool_id) && !row.finalized),
        "expected live rows for the restarted tool cell"
    );

    assert!(state.transcript.apply_event(&transcript_support::tool_end(
        "c1",
        "bash",
        loom_app_client::ToolResult::text("done"),
        false,
        None,
        None,
        None,
    )));
    let scene = compose(&mut state, area, &theme);
    assert_eq!(
        scene.transcript.finalized_prefix_rows(),
        scene.transcript.rows.len()
    );
    assert_eq!(scene.transcript.first_live_row(), None);
    assert!(scene.transcript.rows.iter().all(|row| row.finalized));

    // Streaming assistant output appends live rows and finalizes on message_end.
    assert!(
        state
            .transcript
            .apply_event(&transcript_support::message_start("a2", Role::Assistant))
    );
    assert!(
        state
            .transcript
            .apply_event(&transcript_support::text_delta("a2", 0, "streaming"))
    );
    state.transcript.flush_reveal();
    let scene = compose(&mut state, area, &theme);
    let prefix = scene.transcript.finalized_prefix_rows();
    assert!(prefix < scene.transcript.rows.len());
    assert_eq!(scene.transcript.first_live_row(), Some(prefix));
    assert!(
        scene.transcript.rows[prefix..]
            .iter()
            .any(|row| !row.finalized)
    );

    assert!(
        state
            .transcript
            .apply_event(&transcript_support::message_end(
                "a2",
                Message::assistant(vec![ContentBlock::text("streaming")]),
            ))
    );
    let scene = compose(&mut state, area, &theme);
    assert_eq!(
        scene.transcript.finalized_prefix_rows(),
        scene.transcript.rows.len()
    );
    assert_eq!(scene.transcript.first_live_row(), None);
}

fn assert_scene_bounds(scene: &Scene, width: u16, height: u16) {
    assert_eq!(scene.area, Rect::new(0, 0, width, height));
    let inside = |area: Rect| {
        area.x >= scene.area.x
            && area.y >= scene.area.y
            && area.x + area.width <= scene.area.x + scene.area.width
            && area.y + area.height <= scene.area.y + scene.area.height
    };
    let check_region = |lines: &[Line<'static>], area: Rect, label: &str| {
        assert!(inside(area), "{label} outside scene: {area:?}");
        assert!(
            lines.len() <= area.height as usize,
            "{label} has {} lines for height {}",
            lines.len(),
            area.height
        );
        for line in lines {
            let text: String = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert!(
                display_width(&text) <= area.width as usize,
                "{label} line exceeds width {}: {text:?}",
                area.width
            );
        }
    };
    check_region(&[], scene.transcript.area, "transcript area");
    assert!(scene.transcript.rows.len() <= scene.transcript.area.height as usize);
    if let Some(region) = &scene.attachments {
        check_region(&region.lines, region.area, "attachments");
    }
    if let Some(region) = &scene.composer {
        check_region(&region.lines, region.area, "composer");
    }
    if let Some(region) = &scene.footer {
        check_region(&region.lines, region.area, "footer");
    }
    for overlay in &scene.overlays {
        assert!(
            inside(overlay.area),
            "overlay outside scene: {:?}",
            overlay.area
        );
        check_region(&overlay.lines, overlay.area, "overlay");
    }
    if let Some(cursor) = scene.cursor {
        assert!(cursor.x >= scene.area.x && cursor.x < scene.area.x + scene.area.width);
        assert!(cursor.y >= scene.area.y && cursor.y < scene.area.y + scene.area.height);
        let in_composer = scene.composer.as_ref().is_some_and(|region| {
            cursor.x >= region.area.x
                && cursor.x < region.area.x + region.area.width
                && cursor.y >= region.area.y
                && cursor.y < region.area.y + region.area.height
        });
        let in_modal = scene.overlay(OverlayKind::Modal).is_some_and(|overlay| {
            cursor.x >= overlay.area.x
                && cursor.x < overlay.area.x + overlay.area.width
                && cursor.y >= overlay.area.y
                && cursor.y < overlay.area.y + overlay.area.height
        });
        assert!(
            in_composer || in_modal,
            "cursor {cursor:?} outside live regions"
        );
    }
}

#[test]
fn compose_handles_zero_and_tiny_areas() {
    let sizes = [
        (0, 0),
        (0, 5),
        (5, 0),
        (1, 1),
        (2, 2),
        (3, 3),
        (4, 4),
        (6, 3),
        (10, 5),
        (20, 6),
        (40, 12),
    ];
    let theme = Theme::dark();
    for (width, height) in sizes {
        let area = Rect::new(0, 0, width, height);

        let mut base = conversation_state();
        base.composer.set_text("some text\nsecond line");
        base.attachments.push(AttachmentChip {
            attachment: attachment_ref(),
            name: "a.txt".to_string(),
        });
        base.status_hint = Some("hint".to_string());
        let scene = compose(&mut base, area, &theme);
        assert_scene_bounds(&scene, width, height);

        let mut palette = new_state();
        type_text(&mut palette, "/");
        let scene = compose(&mut palette, area, &theme);
        assert_scene_bounds(&scene, width, height);

        let mut approval_state = new_state();
        approval_state
            .modals
            .push(modal_for_interaction(&approval("int-1")));
        let scene = compose(&mut approval_state, area, &theme);
        assert_scene_bounds(&scene, width, height);

        let mut ask = new_state();
        ask.modals
            .push(modal_for_interaction(&user_input("int-2", "Question?")));
        type_text(&mut ask, "answer");
        let scene = compose(&mut ask, area, &theme);
        assert_scene_bounds(&scene, width, height);
    }

    let mut state = conversation_state();
    let scene = compose(&mut state, Rect::new(0, 0, 0, 0), &theme);
    assert!(scene.transcript.area.width == 0 && scene.transcript.area.height == 0);
    assert!(scene.attachments.is_none());
    assert!(scene.composer.is_none());
    assert!(scene.footer.is_none());
    assert!(scene.overlays.is_empty());
    assert!(scene.cursor.is_none());
}

#[test]
fn tiny_areas_render_frame_matches_composed_scene() {
    for (width, height) in [(1, 1), (2, 2), (3, 3), (4, 4), (6, 3), (10, 5), (20, 6)] {
        let mut base = conversation_state();
        base.composer.set_text("some text");
        base.attachments.push(AttachmentChip {
            attachment: attachment_ref(),
            name: "a.txt".to_string(),
        });
        assert_scene_parity(&mut base, width, height);

        let mut palette = new_state();
        type_text(&mut palette, "/");
        assert_scene_parity(&mut palette, width, height);

        let mut modal_state = new_state();
        modal_state
            .modals
            .push(modal_for_interaction(&approval("int-1")));
        assert_scene_parity(&mut modal_state, width, height);

        let mut ask = new_state();
        ask.modals
            .push(modal_for_interaction(&user_input("int-2", "Question?")));
        type_text(&mut ask, "answer");
        assert_scene_parity(&mut ask, width, height);
    }
}

fn file_match(path: &str, indices: &[usize]) -> FileSearchMatch {
    FileSearchMatch {
        path: path.to_string(),
        score: 10,
        indices: indices.to_vec(),
    }
}

fn drive_file_search(
    state: &mut AppState,
    query: &str,
    matches: Vec<FileSearchMatch>,
    truncated: bool,
) {
    type_text(state, query);
    let search_id = state
        .file_search
        .active_search_id()
        .expect("search id")
        .to_string();
    let mut effects = Vec::new();
    for _ in 0..FILE_SEARCH_DEBOUNCE_TICKS {
        effects.extend(state.handle_tick());
    }
    assert!(effects.iter().any(|effect| matches!(
        effect,
        loom_tui::Effect::FileSearch { search_id: id, .. } if id == &search_id
    )));
    state.apply_rpc(RpcOutcome::FileSearch {
        search_id: search_id.clone(),
        query: query.trim_start_matches('@').to_string(),
        result: Ok(FileSearchResult {
            search_id,
            query: query.trim_start_matches('@').to_string(),
            matches,
            truncated,
        }),
    });
}

fn overlay_text(overlay: &loom_tui::SceneOverlay) -> String {
    overlay
        .lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn scene_parity_for_file_search_palette_and_highlight() {
    let mut state = new_state();
    drive_file_search(
        &mut state,
        "@ma",
        vec![
            file_match("src/main.rs", &[0, 1, 4]),
            file_match("src/lib.rs", &[0, 1, 2]),
            file_match("docs/readme.md", &[0, 1]),
        ],
        true,
    );
    press(&mut state, key(KeyCode::Down));
    assert_eq!(state.file_search.selected_index(), 1);

    let theme = Theme::dark();
    let scene = assert_scene_parity(&mut state, 80, 20);
    let overlay = scene
        .overlay(OverlayKind::FileSearch)
        .expect("file search overlay");
    assert!(overlay.clear);
    assert!(overlay.area.width <= 72);
    assert!(overlay.area.y >= scene.transcript.area.y);
    assert!(
        overlay.area.y + overlay.area.height
            <= scene.transcript.area.y + scene.transcript.area.height
    );
    assert_eq!(overlay.lines.len(), overlay.area.height as usize);
    let text = overlay_text(overlay);
    assert!(text.contains("Files (truncated)"), "{text}");
    assert!(text.contains("src/main.rs"), "{text}");
    assert!(text.contains("src/lib.rs"), "{text}");
    assert!(text.contains("› "), "{text}");

    let unselected = overlay
        .lines
        .iter()
        .find(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
                .contains("src/main.rs")
        })
        .expect("unselected row");
    let spans: Vec<(&str, Style)> = unselected
        .spans
        .iter()
        .map(|span| (span.content.as_ref(), span.style))
        .collect();
    assert!(
        spans
            .iter()
            .any(|(text, style)| *text == "sr" && *style == theme.accent),
        "{spans:?}"
    );
    assert!(
        spans
            .iter()
            .any(|(text, style)| *text == "c/" && *style == theme.base),
        "{spans:?}"
    );

    let selected = overlay
        .lines
        .iter()
        .find(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
                .contains("src/lib.rs")
        })
        .expect("selected row");
    assert!(selected.spans[0].content.as_ref() == "│");
    let highlight = theme
        .selection
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    assert!(
        selected
            .spans
            .iter()
            .any(|span| { span.content.as_ref() == "src" && span.style == highlight }),
        "{:?}",
        selected.spans
    );
    assert!(
        selected
            .spans
            .iter()
            .any(|span| { span.content.as_ref() == "/lib.rs" && span.style == theme.selection }),
        "{:?}",
        selected.spans
    );

    // Very narrow or tiny terminals compose without panicking.
    for (width, height) in [(12, 5), (10, 4), (4, 3), (0, 0)] {
        let _ = compose(&mut state, Rect::new(0, 0, width, height), &theme);
    }
    let wide = compose(&mut state, Rect::new(0, 0, 200, 20), &theme);
    assert!(
        wide.overlay(OverlayKind::FileSearch)
            .is_none_or(|overlay| overlay.area.width <= 72)
    );
}

#[test]
fn file_search_palette_renders_loading_empty_and_error_states() {
    let mut state = new_state();
    type_text(&mut state, "@");
    let theme = Theme::dark();
    let scene = compose(&mut state, Rect::new(0, 0, 80, 20), &theme);
    let overlay = scene
        .overlay(OverlayKind::FileSearch)
        .expect("bare @ popup");
    assert!(overlay_text(overlay).contains("Type a file name after @"));

    let mut state = new_state();
    type_text(&mut state, "@ma");
    let search_id = state
        .file_search
        .active_search_id()
        .expect("search id")
        .to_string();
    let mut effects = Vec::new();
    for _ in 0..FILE_SEARCH_DEBOUNCE_TICKS {
        effects.extend(state.handle_tick());
    }
    assert!(!effects.is_empty());
    assert!(state.file_search.is_loading());
    let scene = compose(&mut state, Rect::new(0, 0, 80, 20), &theme);
    let overlay = scene
        .overlay(OverlayKind::FileSearch)
        .expect("loading popup");
    let text = overlay_text(overlay);
    assert!(text.contains("Files"), "{text}");
    assert!(text.contains("Searching files"), "{text}");

    state.apply_rpc(RpcOutcome::FileSearch {
        search_id: search_id.clone(),
        query: "ma".to_string(),
        result: Ok(FileSearchResult {
            search_id: search_id.clone(),
            query: "ma".to_string(),
            matches: Vec::new(),
            truncated: false,
        }),
    });
    let scene = compose(&mut state, Rect::new(0, 0, 80, 20), &theme);
    let overlay = scene.overlay(OverlayKind::FileSearch).expect("empty popup");
    assert!(overlay_text(overlay).contains("No matching files"));

    state.apply_rpc(RpcOutcome::FileSearch {
        search_id,
        query: "ma".to_string(),
        result: Err(loom_app_client::ClientError::Rpc(
            loom_app_client::RpcError::new(-32000, "workspace is not configured"),
        )),
    });
    let scene = compose(&mut state, Rect::new(0, 0, 80, 20), &theme);
    let overlay = scene.overlay(OverlayKind::FileSearch).expect("error popup");
    let text = overlay_text(overlay);
    assert!(text.contains("workspace is not configured"), "{text}");
    assert!(state.status_hint.is_none());
}
