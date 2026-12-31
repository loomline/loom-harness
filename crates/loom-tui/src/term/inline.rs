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

use super::capability::Multiplexer;
use crate::app::AppState;
use crate::theme::Theme;
use crate::view::inline::compose_inline_live;
use crate::view::side_panel::main_transcript_width;
use crate::width::display_width;

/// Terminal emulator family used to tune inline scrollback and reflow behavior.
///
/// Mirrors the private family taxonomy in `term::capability`; the coordinator
/// should unify both when `capability::TerminalFamily` is made public.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerminalFamily {
    Iterm2,
    Ghostty,
    Kitty,
    WezTerm,
    Alacritty,
    Foot,
    WindowsTerminal,
    VSCode,
    Xterm,
    AppleTerminal,
    #[default]
    Unknown,
}

/// Strategy used to emit committed scrollback rows and clear during reflow.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScrollbackStrategy {
    /// Append finalized rows directly into native scrollback.
    #[default]
    Standard,
    /// Full-screen repaint strategy (used on Windows Terminal).
    FullScreen,
    /// Reset scroll regions before clearing/emitting (used inside Zellij).
    ScrollRegionUp,
}

/// Select the inline scrollback strategy for a terminal family and multiplexer.
///
/// Zellij intercepts outer terminal escape sequences so scroll regions must be
/// reset before reflow clears; Windows Terminal uses `FullScreen`; everything
/// else uses `Standard`.
#[allow(dead_code)]
pub fn scrollback_strategy_for_family(
    family: TerminalFamily,
    multiplexer: Option<Multiplexer>,
) -> ScrollbackStrategy {
    if multiplexer == Some(Multiplexer::Zellij) {
        return ScrollbackStrategy::ScrollRegionUp;
    }
    match family {
        TerminalFamily::WindowsTerminal => ScrollbackStrategy::FullScreen,
        _ => ScrollbackStrategy::Standard,
    }
}

/// Maximum number of committed rows re-emitted during an explicit inline reflow.
///
/// Caps keep explicit resize reflows bounded on large transcripts across
/// terminal emulators with different scrollback insertion speeds.
pub fn reflow_row_cap_for_family(family: TerminalFamily) -> usize {
    match family {
        TerminalFamily::VSCode => 1000,
        TerminalFamily::WezTerm => 3500,
        TerminalFamily::WindowsTerminal => 9000,
        TerminalFamily::Alacritty => 10000,
        _ => 4000,
    }
}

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
    previous_cursor_visible: bool,
    size: Option<(u16, u16)>,
    /// Serialized ANSI bytes for each row of the previously rendered live frame.
    previous_live_rows: Vec<Vec<u8>>,
    scrollback_strategy: ScrollbackStrategy,
    reflow_row_cap: Option<usize>,
}

impl InlineRenderer {
    /// Configure the scrollback strategy used during reflow and commit emission.
    #[allow(dead_code)]
    pub(crate) fn set_scrollback_strategy(&mut self, strategy: ScrollbackStrategy) {
        self.scrollback_strategy = strategy;
    }

    /// Override the maximum number of committed rows re-emitted on reflow.
    #[allow(dead_code)]
    pub(crate) fn set_reflow_row_cap(&mut self, cap: Option<usize>) {
        self.reflow_row_cap = cap;
    }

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
        self.previous_cursor_visible = false;
        self.size = None;
        self.previous_live_rows.clear();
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
    /// up to the active reflow row cap of trailing committed rows at `(width, height)`.
    pub(crate) fn reflow(
        &mut self,
        state: &mut AppState,
        width: u16,
        height: u16,
        theme: &Theme,
        osc133_prompt_zones: bool,
    ) -> Vec<u8> {
        let cap = self
            .reflow_row_cap
            .unwrap_or_else(|| reflow_row_cap_for_family(TerminalFamily::Unknown));
        self.reflow_with_cap(state, width, height, theme, osc133_prompt_zones, cap)
    }

    /// Clear scrollback/visible screen, reset commit watermarks, and re-emit
    /// at most `row_cap` trailing committed rows at `(width, height)`.
    pub(crate) fn reflow_with_cap(
        &mut self,
        state: &mut AppState,
        width: u16,
        height: u16,
        theme: &Theme,
        osc133_prompt_zones: bool,
        row_cap: usize,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        if width == 0 || height == 0 {
            return out;
        }
        match self.scrollback_strategy {
            ScrollbackStrategy::ScrollRegionUp => {
                // Reset any active DECSTBM scroll region before clearing so
                // multiplexers like Zellij do not clamp the clear or reflow.
                out.extend_from_slice(b"\r\x1b[0m\x1b[r\x1b[H\x1b[2J\x1b[3J");
            }
            ScrollbackStrategy::Standard | ScrollbackStrategy::FullScreen => {
                out.extend_from_slice(b"\r\x1b[0m\x1b[H\x1b[2J\x1b[3J");
            }
        }
        self.reset_anchor();
        state.transcript.set_committed_cell_count(0);
        out.extend_from_slice(&self.build_frame_inner(
            state,
            width,
            height,
            theme,
            osc133_prompt_zones,
            Some(row_cap),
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
        self.build_frame_inner(state, width, height, theme, osc133_prompt_zones, None)
    }

    fn build_frame_inner(
        &mut self,
        state: &mut AppState,
        width: u16,
        height: u16,
        theme: &Theme,
        osc133_prompt_zones: bool,
        commit_row_cap: Option<usize>,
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
        let (mut committed, next_cell, content) = state.transcript.commit_finalized_lines_marked(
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

        // On explicit reflow, keep only the newest `cap` committed rows while
        // still advancing watermarks past skipped cells so they do not reappear.
        if let Some(cap) = commit_row_cap
            && committed.len() > cap
        {
            let skip = committed.len() - cap;
            committed.drain(..skip);
        }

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

        let live_width = live.buffer.area.width;
        let mut new_live_rows: Vec<Vec<u8>> = Vec::with_capacity(live_height as usize);
        let mut new_live_widths: Vec<u16> = Vec::with_capacity(live_height as usize);
        for y in 0..live_height {
            let mut row_bytes = Vec::new();
            let written = write_buffer_row(&mut row_bytes, &live.buffer, y, live_width);
            new_live_rows.push(row_bytes);
            new_live_widths.push(written);
        }

        let cursor = live
            .cursor
            .filter(|pos| pos.x < width && pos.y < live_height);
        let (target_row, target_col, target_visible) = match cursor {
            Some(pos) => (pos.y, pos.x, true),
            None => (0, 0, false),
        };

        let mut out = Vec::with_capacity(1024);
        let previous_size = self.size;
        let size_changed = previous_size != Some((width, height));
        let can_diff = self.anchor_known
            && !size_changed
            && committed.is_empty()
            && !self.previous_live_rows.is_empty()
            && self.live_height as usize == self.previous_live_rows.len();

        if can_diff {
            let old_h = self.previous_live_rows.len();
            let new_h = new_live_rows.len();
            let mut cur_row = self.cursor_row as usize;
            let mut painted_any = false;

            let shared_h = old_h.min(new_h);
            for y in 0..shared_h {
                if new_live_rows[y] != self.previous_live_rows[y] {
                    move_to_row(&mut out, &mut cur_row, y);
                    out.extend_from_slice(&new_live_rows[y]);
                    // Only emit EL 0 when the written row did not fill width;
                    // after writing the last column, VT100 pending-wrap leaves
                    // the cursor on col width-1 so EL 0 would erase that cell.
                    if new_live_widths[y] < width {
                        out.extend_from_slice(b"\x1b[K");
                    }
                    painted_any = true;
                }
            }

            if new_h > old_h {
                // Move to the last already-allocated row before emitting \r\n
                // so terminals at the bottom row scroll instead of clamping CUD.
                move_to_row(&mut out, &mut cur_row, old_h - 1);
                for y in old_h..new_h {
                    out.extend_from_slice(b"\x1b[0m\r\n");
                    cur_row = y;
                    out.extend_from_slice(&new_live_rows[y]);
                    if new_live_widths[y] < width {
                        out.extend_from_slice(b"\x1b[K");
                    }
                }
                painted_any = true;
            } else if new_h < old_h {
                move_to_row(&mut out, &mut cur_row, new_h);
                out.extend_from_slice(b"\x1b[0m\x1b[J");
                painted_any = true;
            }

            let cursor_changed = target_row != self.cursor_row
                || target_col != self.cursor_col
                || target_visible != self.previous_cursor_visible;

            if painted_any || cursor_changed {
                move_to_row(&mut out, &mut cur_row, target_row as usize);
                if target_col > 0 {
                    out.extend_from_slice(format!("\x1b[{target_col}C").as_bytes());
                }
                out.extend_from_slice(if target_visible {
                    b"\x1b[?25h"
                } else {
                    b"\x1b[?25l"
                });
            }
            self.cursor_row = target_row;
            self.cursor_col = target_col;
            self.previous_cursor_visible = target_visible;
            self.live_height = live_height;
            self.size = Some((width, height));
            self.previous_live_rows = new_live_rows;
            return out;
        }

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
            self.previous_live_rows.clear();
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
            self.previous_live_rows.clear();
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
            out.extend_from_slice(b"\x1b]8;;\x07\x1b[0m\r\n");
        }
        if osc133_prompt_zones && in_user_zone {
            out.extend_from_slice(super::osc::osc133_marker(
                super::osc::Osc133Marker::CommandExec,
                true,
            ));
        }

        for (y, row_bytes) in new_live_rows.iter().enumerate() {
            out.extend_from_slice(row_bytes);
            if y + 1 < live_height as usize {
                out.extend_from_slice(b"\r\n");
            }
        }

        out.push(b'\r');
        let up = live_height.saturating_sub(1).saturating_sub(target_row);
        if up > 0 {
            out.extend_from_slice(format!("\x1b[{up}A").as_bytes());
        }
        if target_col > 0 {
            out.extend_from_slice(format!("\x1b[{target_col}C").as_bytes());
        }
        out.extend_from_slice(if target_visible {
            b"\x1b[?25h"
        } else {
            b"\x1b[?25l"
        });
        self.cursor_row = target_row;
        self.cursor_col = target_col;
        self.previous_cursor_visible = target_visible;
        self.live_height = live_height;
        self.size = Some((width, height));
        self.previous_live_rows = new_live_rows;
        out
    }
}

/// Move to column 0 of `target_row` from `cur_row` inside the live region.
///
/// Always emits `\r` before CUU/CUD to cancel any VT100 pending-wrap state on
/// the current row before vertical cursor motion.
fn move_to_row(out: &mut Vec<u8>, cur_row: &mut usize, target_row: usize) {
    out.push(b'\r');
    if target_row < *cur_row {
        let up = *cur_row - target_row;
        out.extend_from_slice(format!("\x1b[{up}A").as_bytes());
    } else if target_row > *cur_row {
        let down = target_row - *cur_row;
        out.extend_from_slice(format!("\x1b[{down}B").as_bytes());
    }
    *cur_row = target_row;
}

type StyleKey = (Color, Color, Modifier);

#[allow(dead_code)]
pub(super) fn write_sgr_style(out: &mut Vec<u8>, fg: Color, bg: Color, modifier: Modifier) {
    write_style(out, (fg, bg, modifier));
}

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

fn write_buffer_row(out: &mut Vec<u8>, buffer: &Buffer, y: u16, width: u16) -> u16 {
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
    // Always close any open OSC 8 hyperlink and reset SGR so styles never bleed.
    out.extend_from_slice(b"\x1b]8;;\x07\x1b[0m");
    x
}

#[cfg(test)]
#[path = "inline_tests.rs"]
mod tests;
