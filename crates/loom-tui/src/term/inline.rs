//! Deterministic inline-scrollback renderer.
//!
//! The renderer keeps a bounded live region in place below native scrollback.
//! Finalized transcript rows are serialized once and emitted with newlines so
//! they become permanent scrollback; the live region is cleared and repainted
//! relative to a tracked home position. The terminal cursor is parked either
//! at the scene cursor or hidden at the live-region home so the next frame can
//! return home without cursor-position queries.

use std::collections::HashMap;

use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;

use crate::app::AppState;
use crate::theme::Theme;
use crate::view::inline::compose_inline_live;
use crate::view::side_panel::main_transcript_width;
use crate::width::display_width;

#[derive(Debug, Default)]
pub(crate) struct InlineRenderer {
    committed_cells: usize,
    committed_content: bool,
    generation: Option<u64>,
    watermarks: HashMap<u64, (usize, bool)>,
    anchor_known: bool,
    live_height: u16,
    /// Cursor position relative to the live-region home (row, column).
    cursor_row: u16,
    cursor_col: u16,
    size: Option<(u16, u16)>,
}

impl InlineRenderer {
    /// Forget the physical cursor anchor and per-transcript commit watermarks;
    /// the next frame starts a new segment at the current cursor line without
    /// moving up or clearing history.
    pub(crate) fn reset_anchor(&mut self) {
        self.watermarks.clear();
        self.generation = None;
        self.committed_cells = 0;
        self.committed_content = false;
        self.anchor_known = false;
        self.live_height = 0;
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.size = None;
    }

    /// Bytes that clear the live region and park the cursor at its home row.
    ///
    /// Used when leaving inline mode for the alternate screen so the normal
    /// screen is left with only committed history above the cursor.
    pub(crate) fn leave_normal_screen(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.anchor_known && self.live_height > 0 {
            out.extend_from_slice(b"\r\x1b[0m");
            if self.cursor_row > 0 {
                out.extend_from_slice(format!("\x1b[{}A", self.cursor_row).as_bytes());
            }
            out.extend_from_slice(b"\r\x1b[J\x1b[0m\x1b[?25h");
        }
        self.reset_anchor();
        out
    }

    /// Clear scrollback/visible screen, reset commit watermarks, and re-emit
    /// all source cells at the new `(width, height)`.
    pub(crate) fn reflow(
        &mut self,
        state: &mut AppState,
        width: u16,
        height: u16,
        theme: &Theme,
        osc133_prompt_zones: bool,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        if width == 0 || height == 0 {
            return out;
        }
        out.extend_from_slice(b"\r\x1b[0m\x1b[H\x1b[2J\x1b[3J");
        self.reset_anchor();
        state.transcript.set_committed_cell_count(0);
        out.extend_from_slice(&self.build_frame_with_osc(
            state,
            width,
            height,
            theme,
            osc133_prompt_zones,
        ));
        out
    }

    /// Build the bytes for one inline frame, updating internal anchor state.
    #[cfg(test)]
    pub(crate) fn build_frame(
        &mut self,
        state: &mut AppState,
        width: u16,
        height: u16,
        theme: &Theme,
    ) -> Vec<u8> {
        self.build_frame_with_osc(state, width, height, theme, false)
    }

    /// Build the bytes for one inline frame with optional OSC 133 prompt zone
    /// markers around committed user prompt lines.
    pub(crate) fn build_frame_with_osc(
        &mut self,
        state: &mut AppState,
        width: u16,
        height: u16,
        theme: &Theme,
        osc133_prompt_zones: bool,
    ) -> Vec<u8> {
        state.set_viewport(width as usize, height as usize);
        if width == 0 || height == 0 {
            return Vec::new();
        }

        let generation = state.transcript.generation();
        if self.generation != Some(generation) {
            self.generation = Some(generation);
            let (cells, content) = self
                .watermarks
                .get(&generation)
                .copied()
                .unwrap_or((0, false));
            self.committed_cells = cells;
            self.committed_content = content;
        }
        let options = state.render_options();
        // Finalized rows become native scrollback and cannot re-wrap later, so
        // commit them at the same main-column width the live region uses while
        // the side panel splits the viewport.
        let commit_width = main_transcript_width(width, state.side_panel.is_some());
        let (committed, next_cell, content) = state.transcript.commit_finalized_lines_marked(
            self.committed_cells,
            self.committed_content,
            commit_width as usize,
            theme,
            options,
        );
        self.committed_cells = next_cell;
        self.committed_content = content;
        state.transcript.set_committed_cell_count(next_cell);
        self.watermarks.insert(generation, (next_cell, content));

        let live = compose_inline_live(
            state,
            self.committed_cells,
            self.committed_content,
            width,
            height,
            theme,
        );
        let live_height = live.height;
        if live_height == 0 {
            return Vec::new();
        }

        let mut out = Vec::with_capacity(1024);
        let previous_size = self.size;
        let size_changed = previous_size != Some((width, height));
        let width_changed = previous_size.is_some_and(|(old_width, _)| width != old_width);
        let rows_shrunk = previous_size.is_some_and(|(_, old_height)| height < old_height);
        let safe_relative = if rows_shrunk {
            // Home row is at most old_height - live_height, so a parked cursor
            // cannot exceed this bound. If the new height is greater, the
            // resize could not have clamped the cursor onto committed history.
            let max_cursor_row = previous_size
                .map(|(_, old_height)| {
                    old_height
                        .saturating_sub(self.live_height)
                        .saturating_add(self.cursor_row)
                })
                .unwrap_or(0);
            height > max_cursor_row
        } else {
            true
        };

        if !self.anchor_known {
            out.extend_from_slice(b"\r\x1b[0m");
            self.anchor_known = true;
            self.live_height = 0;
            self.cursor_row = 0;
            self.cursor_col = 0;
        } else if size_changed && (width_changed || (rows_shrunk && !safe_relative)) {
            // Any width change (shrink or widen) or unsafe row shrink can
            // invalidate the pre-resize cursor_row via reflow or clipping;
            // moving up by the stale cursor_row would climb into and erase
            // committed scrollback. Start the repainted live region on a fresh
            // line and reset anchor geometry cleanly.
            out.extend_from_slice(b"\r\n\x1b[0m\r\x1b[J");
            self.anchor_known = true;
            self.live_height = 0;
            self.cursor_row = 0;
            self.cursor_col = 0;
        } else {
            out.extend_from_slice(b"\r\x1b[0m");
            if self.cursor_row > 0 {
                out.extend_from_slice(format!("\x1b[{}A", self.cursor_row).as_bytes());
            }
            out.extend_from_slice(b"\x1b[J");
        }

        let mut in_user_zone = false;
        for (line, is_user) in committed {
            if osc133_prompt_zones {
                if is_user && !in_user_zone {
                    out.extend_from_slice(super::osc::osc133_marker(
                        super::osc::Osc133Marker::PromptStart,
                        true,
                    ));
                    out.extend_from_slice(super::osc::osc133_marker(
                        super::osc::Osc133Marker::CommandStart,
                        true,
                    ));
                    in_user_zone = true;
                } else if !is_user && in_user_zone {
                    out.extend_from_slice(super::osc::osc133_marker(
                        super::osc::Osc133Marker::CommandExec,
                        true,
                    ));
                    in_user_zone = false;
                }
            }
            write_styled_line(&mut out, &line, theme);
            out.extend_from_slice(b"\x1b[0m\r\n");
        }
        if osc133_prompt_zones && in_user_zone {
            out.extend_from_slice(super::osc::osc133_marker(
                super::osc::Osc133Marker::CommandExec,
                true,
            ));
        }

        let live_width = live.buffer.area.width;
        for y in 0..live_height {
            out.extend_from_slice(b"\x1b[0m");
            write_buffer_row(&mut out, &live.buffer, y, live_width);
            if y + 1 < live_height {
                out.extend_from_slice(b"\x1b[0m\r\n");
            }
        }

        out.extend_from_slice(b"\r");
        let cursor = live
            .cursor
            .filter(|pos| pos.x < width && pos.y < live_height);
        match cursor {
            Some(pos) => {
                let up = live_height.saturating_sub(1).saturating_sub(pos.y);
                if up > 0 {
                    out.extend_from_slice(format!("\x1b[{up}A").as_bytes());
                }
                if pos.x > 0 {
                    out.extend_from_slice(format!("\x1b[{}C", pos.x).as_bytes());
                }
                out.extend_from_slice(b"\x1b[?25h");
                self.cursor_row = pos.y;
                self.cursor_col = pos.x;
            }
            None => {
                let up = live_height.saturating_sub(1);
                if up > 0 {
                    out.extend_from_slice(format!("\x1b[{up}A").as_bytes());
                }
                out.extend_from_slice(b"\x1b[?25l");
                self.cursor_row = 0;
                self.cursor_col = 0;
            }
        }
        self.live_height = live_height;
        self.size = Some((width, height));
        out
    }
}

type StyleKey = (Color, Color, Modifier);

fn write_style(out: &mut Vec<u8>, key: StyleKey) {
    let (fg, bg, modifier) = key;
    out.extend_from_slice(b"\x1b[0m");
    let mut codes: Vec<String> = Vec::new();
    if modifier.contains(Modifier::BOLD) {
        codes.push("1".to_string());
    }
    if modifier.contains(Modifier::DIM) {
        codes.push("2".to_string());
    }
    if modifier.contains(Modifier::ITALIC) {
        codes.push("3".to_string());
    }
    if modifier.contains(Modifier::UNDERLINED) {
        codes.push("4".to_string());
    }
    if modifier.contains(Modifier::SLOW_BLINK) {
        codes.push("5".to_string());
    }
    if modifier.contains(Modifier::RAPID_BLINK) {
        codes.push("6".to_string());
    }
    if modifier.contains(Modifier::REVERSED) {
        codes.push("7".to_string());
    }
    if modifier.contains(Modifier::HIDDEN) {
        codes.push("8".to_string());
    }
    if modifier.contains(Modifier::CROSSED_OUT) {
        codes.push("9".to_string());
    }
    push_color_codes(&mut codes, fg, true);
    push_color_codes(&mut codes, bg, false);
    if !codes.is_empty() {
        out.extend_from_slice(b"\x1b[");
        out.extend_from_slice(codes.join(";").as_bytes());
        out.push(b'm');
    }
}

fn push_color_codes(codes: &mut Vec<String>, color: Color, foreground: bool) {
    let push_basic = |codes: &mut Vec<String>, code: u16| {
        codes.push(if foreground { code } else { code + 10 }.to_string());
    };
    match color {
        Color::Reset => {}
        Color::Black => push_basic(codes, 30),
        Color::Red => push_basic(codes, 31),
        Color::Green => push_basic(codes, 32),
        Color::Yellow => push_basic(codes, 33),
        Color::Blue => push_basic(codes, 34),
        Color::Magenta => push_basic(codes, 35),
        Color::Cyan => push_basic(codes, 36),
        Color::Gray => push_basic(codes, 37),
        Color::DarkGray => push_basic(codes, 90),
        Color::LightRed => push_basic(codes, 91),
        Color::LightGreen => push_basic(codes, 92),
        Color::LightYellow => push_basic(codes, 93),
        Color::LightBlue => push_basic(codes, 94),
        Color::LightMagenta => push_basic(codes, 95),
        Color::LightCyan => push_basic(codes, 96),
        Color::White => push_basic(codes, 97),
        Color::Indexed(index) => {
            if foreground {
                codes.push(format!("38;5;{index}"));
            } else {
                codes.push(format!("48;5;{index}"));
            }
        }
        Color::Rgb(r, g, b) => {
            if foreground {
                codes.push(format!("38;2;{r};{g};{b}"));
            } else {
                codes.push(format!("48;2;{r};{g};{b}"));
            }
        }
    }
}

fn write_styled_line(out: &mut Vec<u8>, line: &Line<'_>, theme: &Theme) {
    let line_style = theme.base.patch(line.style);
    let mut last: Option<StyleKey> = None;
    for span in &line.spans {
        let style = line_style.patch(span.style);
        let key = resolved_key(style);
        if last != Some(key) {
            write_style(out, key);
            last = Some(key);
        }
        for ch in span.content.chars() {
            if ch.is_control() {
                out.push(b' ');
            } else {
                let mut buffer = [0_u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
            }
        }
    }
    if last.is_some() {
        out.extend_from_slice(b"\x1b[0m");
    }
}

fn resolved_key(style: Style) -> StyleKey {
    let fg = style.fg.unwrap_or(Color::Reset);
    let bg = style.bg.unwrap_or(Color::Reset);
    let modifier = style.add_modifier.difference(style.sub_modifier);
    (fg, bg, modifier)
}

fn write_buffer_row(out: &mut Vec<u8>, buffer: &Buffer, y: u16, width: u16) {
    let mut x = 0u16;
    let mut last: Option<StyleKey> = None;
    while x < width {
        let cell = &buffer[(x, y)];
        let raw_symbol = cell.symbol();
        let symbol = if raw_symbol.is_empty() || raw_symbol.chars().any(char::is_control) {
            " "
        } else {
            raw_symbol
        };
        let symbol_width = display_width(symbol).max(1) as u16;
        if x.saturating_add(symbol_width) > width {
            break;
        }
        let key = (cell.fg, cell.bg, cell.modifier);
        if last != Some(key) {
            write_style(out, key);
            last = Some(key);
        }
        out.extend_from_slice(symbol.as_bytes());
        x = x.saturating_add(symbol_width);
    }
    if last.is_some() {
        out.extend_from_slice(b"\x1b[0m");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_app_client::{ContentBlock, Message, Role, ToolResult};
    use loom_app_client::{SessionInfo, SessionStatus, Snapshot, SnapshotMessage};
    use loom_protocol::{MessageDelta, SessionEvent};
    use serde_json::json;
    use vt100::Parser;

    use crate::app::{AppState, Modal, SidePanelStatus, SubagentSidePanel};
    use crate::transcript::{RenderOptions, Transcript};

    fn snapshot(messages: Vec<Message>) -> Snapshot {
        Snapshot {
            session_id: "session".to_string(),
            log_epoch: 1,
            seq: 1,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: SessionInfo::default(),
            messages: messages
                .into_iter()
                .map(|message| SnapshotMessage {
                    entry_id: None,
                    message,
                })
                .collect(),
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
        }
    }

    fn state_from(messages: Vec<Message>) -> AppState {
        AppState::from_snapshot(&snapshot(messages)).with_workspace("/work")
    }

    fn frame(renderer: &mut InlineRenderer, state: &mut AppState, w: u16, h: u16) -> String {
        let bytes = renderer.build_frame(state, w, h, &Theme::dark());
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn streaming_delta(index: usize, delta: &str) -> SessionEvent {
        SessionEvent::MessageDelta {
            message_id: "a1".to_string(),
            delta: MessageDelta::TextDelta {
                index,
                delta: delta.to_string(),
            },
        }
    }

    fn state_with_panel(parent: Vec<Message>) -> AppState {
        let mut state = state_from(parent);
        let mut panel = SubagentSidePanel::loading("child-inline");
        panel.status = SidePanelStatus::Ready;
        panel.transcript = Transcript::from_snapshot_messages(&[SnapshotMessage {
            entry_id: None,
            message: Message::assistant_text("CHILD_PANEL_OUTPUT"),
        }]);
        state.side_panel = Some(panel);
        state
    }

    fn screen_rows(screen: &vt100::Screen, width: u16, height: u16) -> Vec<String> {
        (0..height)
            .map(|row| {
                (0..width)
                    .map(|col| {
                        screen
                            .cell(row, col)
                            .map(|cell| cell.contents())
                            .unwrap_or_default()
                    })
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn startup_replay_commits_finalized_history_once() {
        let mut state = state_from(vec![
            Message::user("STARTUP_PROMPT"),
            Message::assistant_text("STARTUP_ANSWER"),
        ]);
        let mut renderer = InlineRenderer::default();

        let first = frame(&mut renderer, &mut state, 80, 24);
        assert!(first.contains("STARTUP_PROMPT"), "{first}");
        assert!(first.contains("STARTUP_ANSWER"), "{first}");
        assert_eq!(renderer.committed_cells, 2);
        assert!(renderer.committed_content);
        assert!(renderer.live_height <= 24);

        let second = frame(&mut renderer, &mut state, 80, 24);
        assert!(!second.contains("STARTUP_PROMPT"), "{second}");
        assert!(!second.contains("STARTUP_ANSWER"), "{second}");
        assert_eq!(renderer.committed_cells, 2);
        assert!(
            second.contains("\x1b[J"),
            "live region redraw clears in place"
        );
    }

    #[test]
    fn streaming_rows_stay_live_until_finalized_then_commit_once() {
        let mut state = state_from(Vec::new());
        let mut renderer = InlineRenderer::default();
        state.transcript.apply_event(&SessionEvent::MessageStart {
            message_id: "a1".to_string(),
            role: Role::Assistant,
            turn_id: "turn-1".to_string(),
        });
        state
            .transcript
            .set_reveal_mode(crate::transcript::StreamingRevealMode::Instant);
        state
            .transcript
            .apply_event(&streaming_delta(0, "STREAM_OLD"));

        let mut parser = Parser::new(24, 80, 100);
        let live = frame(&mut renderer, &mut state, 80, 24);
        assert!(live.contains("STREAM_OLD"), "{live}");
        assert_eq!(renderer.committed_cells, 0);
        parser.process(live.as_bytes());
        assert!(parser.screen().contents().contains("STREAM_OLD"));

        state.transcript.apply_event(&SessionEvent::MessageEnd {
            message_id: "a1".to_string(),
            message: Message::assistant_text("FINAL_ANSWER"),
            context: None,
        });
        let committed = frame(&mut renderer, &mut state, 80, 24);
        assert!(committed.contains("FINAL_ANSWER"), "{committed}");
        assert_eq!(renderer.committed_cells, 1);
        parser.process(committed.as_bytes());
        let screen = parser.screen().contents();
        assert!(screen.contains("FINAL_ANSWER"), "{screen}");
        assert!(!screen.contains("STREAM_OLD"), "{screen}");

        let idle = frame(&mut renderer, &mut state, 80, 24);
        assert!(!idle.contains("FINAL_ANSWER"), "{idle}");
        assert_eq!(renderer.committed_cells, 1);
    }

    #[test]
    fn commit_boundary_stops_at_unfinalized_cell_and_resumes() {
        let mut sn = snapshot(vec![
            Message::user("COMMITTED_USER"),
            Message::assistant(vec![ContentBlock::tool_call(
                "call-1",
                "demo_tool",
                json!({"action": "run"}),
            )]),
        ]);
        sn.status = SessionStatus::Running;
        let mut transcript = Transcript::from_snapshot(&sn);
        let theme = Theme::dark();
        let options = RenderOptions::default();
        let (rows, next, content) =
            transcript.commit_finalized_lines(0, false, 80, &theme, options);
        let text: Vec<String> = rows.iter().map(line_text).collect();
        assert!(text.iter().any(|line| line.contains("COMMITTED_USER")));
        assert!(!text.iter().any(|line| line.contains("demo_tool")));
        // The finalized user cell and empty finalized assistant cell are
        // consumed; the running tool cell stops the commit.
        assert_eq!(next, 2);
        assert!(content);

        let (again, next_again, _) =
            transcript.commit_finalized_lines(next, content, 80, &theme, options);
        assert!(again.is_empty());
        assert_eq!(next_again, next);

        transcript.apply_event(&SessionEvent::ToolEnd {
            tool_call_id: "call-1".to_string(),
            tool_name: "demo_tool".to_string(),
            result: ToolResult::text("DONE_OUTPUT"),
            is_error: false,
            error: None,
            duration_ms: Some(5),
            truncated: None,
        });
        let (rows, next, _) = transcript.commit_finalized_lines(next, content, 80, &theme, options);
        assert_eq!(next, 3);
        assert!(!rows.is_empty());
        assert!(
            rows[0].spans.is_empty(),
            "separator is inserted before the resumed cell"
        );
        let text: Vec<String> = rows.iter().map(line_text).collect();
        assert!(
            text.iter().any(|line| line.contains("DONE_OUTPUT")),
            "{text:?}"
        );
    }

    #[test]
    fn resize_redraws_live_region_without_rewriting_committed_history() {
        let mut state = state_from(vec![Message::user("RESIZE_HISTORY")]);
        let mut renderer = InlineRenderer::default();
        let mut parser = Parser::new(12, 80, 100);
        let first = frame(&mut renderer, &mut state, 80, 12);
        parser.process(first.as_bytes());
        assert!(parser.screen().contents().contains("RESIZE_HISTORY"));
        assert_eq!(renderer.committed_cells, 1);

        parser.set_size(8, 60);
        let resized = frame(&mut renderer, &mut state, 60, 8);
        assert!(!resized.contains("RESIZE_HISTORY"), "{resized}");
        assert_eq!(renderer.committed_cells, 1);
        assert!(renderer.live_height <= 8);
        parser.process(resized.as_bytes());
        assert!(parser.screen().contents().contains("RESIZE_HISTORY"));
        assert!(parser.screen().contents().contains("session"));

        parser.set_size(10, 100);
        let widened = frame(&mut renderer, &mut state, 100, 10);
        assert!(!widened.contains("RESIZE_HISTORY"), "{widened}");
        assert_eq!(renderer.committed_cells, 1);
        assert!(renderer.live_height <= 10);
    }

    #[test]
    fn modal_and_palette_render_inside_bounded_live_region() {
        let mut state = state_from(vec![Message::user("COMMITTED")]);
        let mut renderer = InlineRenderer::default();
        let initial = frame(&mut renderer, &mut state, 60, 20);
        assert!(initial.contains("COMMITTED"));
        assert_eq!(renderer.committed_cells, 1);

        state.modals.push(Modal::Info {
            title: "InlineModalTitle".to_string(),
            body: "InlineModalBody".to_string(),
            scroll: 0,
        });
        let modal = frame(&mut renderer, &mut state, 60, 20);
        assert_eq!(renderer.committed_cells, 1);
        assert!(renderer.live_height <= 20);
        assert!(modal.contains("InlineModalTitle"), "{modal}");
        assert!(modal.contains("InlineModalBody"), "{modal}");
        assert!(
            modal.contains("\x1b[?25l"),
            "composer cursor is suppressed while a modal is open"
        );
        assert!(!modal.contains("COMMITTED"), "history is not recommitted");

        state.modals.clear();
        state.composer.set_text("/dis");
        state.sync_palette();
        let palette = frame(&mut renderer, &mut state, 60, 20);
        assert_eq!(renderer.committed_cells, 1);
        assert!(renderer.live_height <= 20);
        assert!(palette.contains("Commands"), "{palette}");
        assert!(palette.contains("/display"), "{palette}");
        assert!(!palette.contains("COMMITTED"));
    }

    #[test]
    fn snapshot_replacement_starts_new_segment_without_erasing_history() {
        let mut state = state_from(vec![Message::user("OLD_HISTORY")]);
        let mut renderer = InlineRenderer::default();
        let mut parser = Parser::new(20, 80, 100);
        let first = frame(&mut renderer, &mut state, 80, 20);
        assert!(first.contains("OLD_HISTORY"));
        assert_eq!(renderer.committed_cells, 1);
        parser.process(first.as_bytes());

        state
            .transcript
            .replace_snapshot(&snapshot(vec![Message::user("NEW_HISTORY")]));
        let next = frame(&mut renderer, &mut state, 80, 20);
        assert_eq!(renderer.committed_cells, 1);
        assert!(next.contains("NEW_HISTORY"), "{next}");
        assert!(!next.contains("OLD_HISTORY"), "{next}");
        assert!(!next.contains("\x1b[2J"), "history is never cleared");
        parser.process(next.as_bytes());
        let screen = parser.screen().contents();
        assert!(screen.contains("OLD_HISTORY"), "{screen}");
        assert!(screen.contains("NEW_HISTORY"), "{screen}");
    }

    #[test]
    fn tiny_terminals_and_long_live_content_degrade_safely() {
        let mut state = state_from(vec![Message::user("SMALL")]);
        let mut renderer = InlineRenderer::default();
        assert!(
            renderer
                .build_frame(&mut state, 0, 0, &Theme::dark())
                .is_empty()
        );
        assert!(
            renderer
                .build_frame(&mut state, 80, 0, &Theme::dark())
                .is_empty()
        );
        assert!(
            renderer
                .build_frame(&mut state, 0, 24, &Theme::dark())
                .is_empty()
        );
        let one = renderer.build_frame(&mut state, 1, 1, &Theme::dark());
        assert!(!one.is_empty());
        assert!(renderer.live_height <= 1);

        let long = "LIVE_LINE\n".repeat(200);
        let mut state = state_from(Vec::new());
        let mut renderer = InlineRenderer::default();
        state.transcript.apply_event(&SessionEvent::MessageStart {
            message_id: "a1".to_string(),
            role: Role::Assistant,
            turn_id: "turn-1".to_string(),
        });
        state.transcript.apply_event(&streaming_delta(0, &long));
        let output = frame(&mut renderer, &mut state, 40, 10);
        assert!(renderer.live_height <= 10);
        assert!(renderer.live_height > 0);
        assert_eq!(renderer.committed_cells, 0);
        assert!(output.len() < long.len() * 8, "live output stays bounded");
        assert!(
            !output.contains("LIVE_LINE\nLIVE_LINE\nLIVE_LINE"),
            "bounded rows"
        );
    }

    #[test]
    fn inline_commits_finalized_lines_at_main_width_with_side_panel_open() {
        let mut state = state_with_panel(vec![Message::user("PARENTWORD ".repeat(12))]);
        let mut renderer = InlineRenderer::default();
        let output = renderer.build_frame(&mut state, 100, 20, &Theme::dark());
        assert_eq!(renderer.committed_cells, 1);

        let mut parser = Parser::new(30, 100, 1000);
        parser.process(&output);
        let rows = screen_rows(parser.screen(), 100, 30);
        let parent_rows: Vec<&String> = rows
            .iter()
            .filter(|line| line.contains("PARENTWORD"))
            .collect();
        assert!(
            parent_rows.len() >= 3,
            "parent should wrap at the main width: {parent_rows:?}"
        );
        for line in &parent_rows {
            assert!(
                line.chars().skip(60).all(|c| c == ' '),
                "finalized line crossed main width: {line:?}"
            );
        }
        let joined = rows.join("\n");
        assert!(joined.contains("CHILD_PANEL_OUTPUT"), "{joined}");
        assert!(joined.contains("session child-inline"), "{joined}");

        state.transcript.apply_event(&SessionEvent::MessageStart {
            message_id: "a1".to_string(),
            role: Role::Assistant,
            turn_id: "turn-1".to_string(),
        });
        state
            .transcript
            .set_reveal_mode(crate::transcript::StreamingRevealMode::Instant);
        state
            .transcript
            .apply_event(&streaming_delta(0, &"LIVEWORD ".repeat(10)));
        let live_output = renderer.build_frame(&mut state, 100, 20, &Theme::dark());
        assert_eq!(renderer.committed_cells, 1);
        let mut live_parser = Parser::new(20, 100, 1000);
        live_parser.process(&live_output);
        let live_rows = screen_rows(live_parser.screen(), 100, 20);
        let main_of = |line: &String| -> String { line.chars().take(60).collect() };
        let live_word_rows = live_rows
            .iter()
            .filter(|line| main_of(line).contains("LIVEWORD"))
            .count();
        assert!(live_word_rows >= 2, "{live_rows:?}");
        for line in &live_rows {
            let main = main_of(line);
            assert!(
                !main.contains("CHILD_PANEL_OUTPUT"),
                "panel output crossed into main width: {line:?}"
            );
            if main.contains("LIVEWORD") {
                assert!(
                    !main.contains('│'),
                    "live transcript row crossed into panel columns: {line:?}"
                );
            }
        }
        let live_word_count: usize = live_rows
            .iter()
            .map(|line| main_of(line).matches("LIVEWORD").count())
            .sum();
        assert_eq!(live_word_count, 10, "{live_rows:?}");
        let side_of = |line: &String| -> String { line.chars().skip(60).collect() };
        let side_joined = live_rows.iter().map(side_of).collect::<Vec<_>>().join("\n");
        assert!(side_joined.contains("CHILD_PANEL_OUTPUT"), "{live_rows:?}");
        assert!(
            side_joined.contains("session child-inline"),
            "{live_rows:?}"
        );
        assert!(
            live_rows
                .iter()
                .any(|line| line.chars().nth(60) == Some('│')),
            "panel separator missing at column 60: {live_rows:?}"
        );
    }

    #[test]
    fn ansi_serializer_emits_theme_styles_for_vt100() {
        let mut state = state_from(vec![Message::user("STYLED")]);
        let mut renderer = InlineRenderer::default();
        let output = renderer.build_frame(&mut state, 80, 24, &Theme::dark());
        let mut parser = Parser::new(24, 80, 100);
        parser.process(&output);
        let screen = parser.screen();
        assert!(screen.contents().contains("STYLED"));
        let cells: Vec<_> = screen.cell(0, 0).into_iter().collect();
        assert!(!cells.is_empty());
        assert!(
            !matches!(cells[0].fgcolor(), vt100::Color::Default),
            "user marker should carry a resolved foreground color"
        );
    }

    #[test]
    fn switching_tabs_preserves_per_transcript_commit_watermarks() {
        let mut tab_a = state_from(vec![
            Message::user("TAB_A_ONE"),
            Message::assistant_text("TAB_A_TWO"),
        ]);
        let mut tab_b = state_from(vec![
            Message::user("TAB_B_ONE"),
            Message::assistant_text("TAB_B_TWO"),
        ]);
        let mut renderer = InlineRenderer::default();

        let first_a = frame(&mut renderer, &mut tab_a, 80, 24);
        assert!(first_a.contains("TAB_A_ONE"), "{first_a}");
        assert!(first_a.contains("TAB_A_TWO"), "{first_a}");
        assert_eq!(renderer.committed_cells, 2);

        let to_b = frame(&mut renderer, &mut tab_b, 80, 24);
        assert!(to_b.contains("TAB_B_ONE"), "{to_b}");
        assert!(to_b.contains("TAB_B_TWO"), "{to_b}");
        assert_eq!(renderer.committed_cells, 2);

        let back_to_a = frame(&mut renderer, &mut tab_a, 80, 24);
        assert!(!back_to_a.contains("TAB_A_ONE"), "{back_to_a}");
        assert!(!back_to_a.contains("TAB_A_TWO"), "{back_to_a}");
        assert_eq!(renderer.committed_cells, 2);

        // Reloading via a fresh live-only transcript starts at watermark 0.
        let mut live_a = state_from(Vec::new());
        live_a.transcript = Transcript::new();
        live_a
            .transcript
            .push_notice("LIVE_A", crate::transcript::NoticeLevel::Dim);
        let mut live_b = state_from(Vec::new());
        live_b.transcript = Transcript::new();
        live_b
            .transcript
            .push_notice("LIVE_B", crate::transcript::NoticeLevel::Dim);

        let out_live_a = frame(&mut renderer, &mut live_a, 80, 24);
        assert!(out_live_a.contains("LIVE_A"), "{out_live_a}");
        let out_live_b = frame(&mut renderer, &mut live_b, 80, 24);
        assert!(out_live_b.contains("LIVE_B"), "{out_live_b}");
    }

    #[test]
    fn width_shrink_preserves_committed_scrollback_history() {
        let mut state = state_from(vec![
            Message::user("COMMITTED_MARKER_ONE"),
            Message::user("COMMITTED_MARKER_TWO"),
        ]);
        let mut renderer = InlineRenderer::default();
        let mut parser = vt100::Parser::new(24, 80, 0);

        let initial = frame(&mut renderer, &mut state, 80, 24);
        parser.process(initial.as_bytes());
        assert!(parser.screen().contents().contains("COMMITTED_MARKER_ONE"));
        assert!(parser.screen().contents().contains("COMMITTED_MARKER_TWO"));

        // Narrow without shrinking height: committed history must stay intact.
        let narrowed = frame(&mut renderer, &mut state, 39, 24);
        parser.set_size(24, 39);
        parser.process(narrowed.as_bytes());
        let contents = parser.screen().contents();
        assert!(
            contents.contains("COMMITTED_MARKER_ONE") && contents.contains("COMMITTED_MARKER_TWO"),
            "width shrink erased committed scrollback:\n{contents}"
        );
    }

    #[test]
    fn width_widen_never_climbs_with_stale_cursor_row() {
        let mut state = state_from(vec![
            Message::user("COMMITTED_SCROLLBACK_KEEP_A"),
            Message::user("COMMITTED_SCROLLBACK_KEEP_B"),
        ]);
        // Multi-line composer text puts the parked cursor on a row > 0 inside
        // the live region at the narrow width.
        state.composer.set_text("line1\nline2\nline3\nline4");
        let mut renderer = InlineRenderer::default();
        let mut parser = vt100::Parser::new(24, 40, 100);

        let initial = frame(&mut renderer, &mut state, 40, 24);
        parser.process(initial.as_bytes());
        let old_cursor_row = renderer.cursor_row;
        assert!(
            old_cursor_row > 0,
            "expected cursor below live home row, got {old_cursor_row}"
        );

        let widened = frame(&mut renderer, &mut state, 100, 24);
        let stale_cuu = format!("\x1b[{old_cursor_row}A");
        assert!(
            widened.starts_with("\r\n\x1b[0m\r\x1b[J"),
            "width widen must move to a fresh line before clearing: {widened:?}"
        );
        assert!(
            !widened.starts_with(&format!("\r\x1b[0m{stale_cuu}")),
            "width widen must not emit stale CUU into scrollback: {widened:?}"
        );
        parser.set_size(24, 100);
        parser.process(widened.as_bytes());
        let contents = parser.screen().contents();
        assert!(
            contents.contains("COMMITTED_SCROLLBACK_KEEP_A")
                && contents.contains("COMMITTED_SCROLLBACK_KEEP_B"),
            "width widen erased committed scrollback:\n{contents}"
        );
    }
}
