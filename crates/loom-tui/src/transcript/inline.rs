//! Inline-scrollback transcript helpers: finalized-prefix extraction and live
//! tail rendering for the dynamic region below native scrollback.

use ratatui::text::Line;

use crate::theme::Theme;

use super::{RenderOptions, Transcript, TranscriptRow, Viewport};

impl Transcript {
    /// Consume the finalized prefix starting at `from_cell`.
    ///
    /// Returns the committed lines, the next uncommitted cell index, and
    /// whether any committed content exists (including earlier segments when
    /// `had_content` is true). Empty finalized cells are consumed without
    /// emitting rows. Rendering stops at the first unfinalized cell so live
    /// content can never be committed ahead of an earlier live cell.
    pub fn commit_finalized_lines(
        &mut self,
        from_cell: usize,
        had_content: bool,
        width: usize,
        theme: &Theme,
        options: RenderOptions,
    ) -> (Vec<Line<'static>>, usize, bool) {
        let (rows, next, content) =
            self.commit_finalized_lines_marked(from_cell, had_content, width, theme, options);
        (
            rows.into_iter().map(|(line, _)| line).collect(),
            next,
            content,
        )
    }

    /// Record how many leading cells have been committed to inline scrollback.
    pub(crate) fn set_committed_cell_count(&mut self, count: usize) {
        self.committed_cell_count = count.min(self.cells.len());
    }

    /// Consume the finalized prefix starting at `from_cell`, tagging each row
    /// with whether it belongs to a user prompt cell (for OSC 133 markers).
    pub fn commit_finalized_lines_marked(
        &mut self,
        from_cell: usize,
        had_content: bool,
        width: usize,
        theme: &Theme,
        options: RenderOptions,
    ) -> (Vec<(Line<'static>, bool)>, usize, bool) {
        self.last_render_theme = *theme;
        let width = width.max(1);
        let len = self.cells.len();
        let mut next = from_cell.min(len);
        let mut rows = Vec::new();
        let mut content = had_content;
        while next < len {
            if !self.cells[next].is_finalized() {
                break;
            }
            let is_user = matches!(self.cells[next].kind, super::CellKind::User { .. });
            let renderers = &self.tool_renderers;
            let descriptors = &self.render_descriptors;
            let markdown_transforms = &self.markdown_transforms;
            let spinner_tick = self.spinner_tick;
            let cell_options = self.effective_options_for_cell(&self.cells[next], options);
            self.cells[next].ensure_lines(
                width,
                &super::render::CellRenderContext {
                    theme,
                    options: cell_options,
                    spinner_tick,
                    renderers,
                    descriptors,
                    markdown_transforms,
                },
            );
            let lines = self.cells[next].cached_lines();
            if !lines.is_empty() {
                if content {
                    rows.push((Line::default(), false));
                }
                for line in lines {
                    rows.push((line.clone(), is_user));
                }
                content = true;
            }
            next += 1;
        }
        self.committed_cell_count = self.committed_cell_count.max(next);
        (rows, next, content)
    }

    /// Total rows of the uncommitted suffix starting at `from_cell`.
    ///
    /// A leading separator row counts when earlier committed content exists
    /// and the suffix has any nonempty cell. Ensures cached lines at `width`.
    pub fn remaining_total_rows(
        &mut self,
        from_cell: usize,
        has_previous_content: bool,
        width: usize,
        theme: &Theme,
        options: RenderOptions,
    ) -> usize {
        let width = width.max(1);
        let len = self.cells.len();
        let start = from_cell.min(len);
        self.last_render_theme = *theme;
        let mut total = 0usize;
        let mut any = has_previous_content;
        let spinner_tick = self.spinner_tick;
        let cell_options: Vec<RenderOptions> = self.cells[start..]
            .iter()
            .map(|cell| self.effective_options_for_cell(cell, options))
            .collect();
        let renderers = &self.tool_renderers;
        let descriptors = &self.render_descriptors;
        let markdown_transforms = &self.markdown_transforms;
        for (cell, opts) in self.cells[start..].iter_mut().zip(cell_options) {
            cell.ensure_lines(
                width,
                &super::render::CellRenderContext {
                    theme,
                    options: opts,
                    spinner_tick,
                    renderers,
                    descriptors,
                    markdown_transforms,
                },
            );
            let len = cell.cached_lines().len();
            if len == 0 {
                continue;
            }
            if any {
                total += 1;
            }
            total += len;
            any = true;
        }
        total
    }

    /// Render the uncommitted suffix viewport rows.
    ///
    /// The suffix is treated as a document of its own: follow/top scroll state
    /// and the stored viewport apply to the remaining rows. A blank separator
    /// row is included before the first nonempty suffix cell when committed
    /// content precedes it; that separator is never finalized.
    pub fn render_live_rows(
        &mut self,
        from_cell: usize,
        has_previous_content: bool,
        width: usize,
        height: usize,
        theme: &Theme,
        options: RenderOptions,
    ) -> Vec<TranscriptRow> {
        let width = width.max(1);
        let len = self.cells.len();
        let start = from_cell.min(len);
        self.last_render_theme = *theme;
        let spinner_tick = self.spinner_tick;
        let cell_options: Vec<RenderOptions> = self.cells[start..]
            .iter()
            .map(|cell| self.effective_options_for_cell(cell, options))
            .collect();
        let renderers = &self.tool_renderers;
        let descriptors = &self.render_descriptors;
        let markdown_transforms = &self.markdown_transforms;
        for (cell, opts) in self.cells[start..].iter_mut().zip(cell_options) {
            cell.ensure_lines(
                width,
                &super::render::CellRenderContext {
                    theme,
                    options: opts,
                    spinner_tick,
                    renderers,
                    descriptors,
                    markdown_transforms,
                },
            );
        }

        let mut total = 0usize;
        let mut any = has_previous_content;
        let mut target_row: Option<usize> = None;
        for cell in &self.cells[start..] {
            let lines = cell.cached_lines();
            if lines.is_empty() {
                continue;
            }
            if any {
                total += 1;
            }
            let cell_start = total;
            total += lines.len();
            if let Some(target) = self.pending_scroll.as_ref()
                && cell.id() == target.cell_id
            {
                let row = cell_start + target.resolve_line(lines, width);
                target_row = Some(if target.before {
                    row.saturating_sub(1)
                } else {
                    row
                });
            }
            any = true;
        }

        if let Some(target) = self.pending_scroll.take()
            && let Some(row) = target_row
        {
            self.follow = false;
            let height = height.max(1);
            let max_top = total.saturating_sub(height);
            let desired = if target.center {
                row.saturating_sub(height.saturating_sub(1) / 2)
            } else {
                row
            };
            self.top = desired.min(max_top);
        }
        let max_top = total.saturating_sub(height);
        let top = if self.follow {
            max_top
        } else {
            self.top.min(max_top)
        };
        self.top = top;
        if self.follow {
            self.unseen_output = false;
        }
        let end = top.saturating_add(height).min(total);
        self.viewport = Viewport {
            width,
            height,
            total,
        };
        let mut out = Vec::new();
        if end <= top {
            return out;
        }
        let mut cursor = 0usize;
        let mut any = has_previous_content;
        let mut previous_finalized = false;
        for cell in &self.cells[start..] {
            let lines = cell.cached_lines();
            if lines.is_empty() {
                continue;
            }
            let finalized = cell.is_finalized();
            let cell_id = cell.id();
            if any {
                if cursor >= top && cursor < end {
                    out.push(TranscriptRow {
                        line: Line::default(),
                        cell_id: None,
                        line_index: None,
                        document_row: cursor,
                        finalized: previous_finalized && finalized,
                    });
                }
                cursor += 1;
            }
            any = true;
            let cell_start = cursor;
            let cell_end = cell_start + lines.len();
            let from = top.max(cell_start);
            let to = end.min(cell_end);
            if from < to {
                for (index, line) in lines
                    .iter()
                    .enumerate()
                    .take(to - cell_start)
                    .skip(from - cell_start)
                {
                    out.push(TranscriptRow {
                        line: line.clone(),
                        cell_id: Some(cell_id),
                        line_index: Some(index),
                        document_row: cell_start + index,
                        finalized,
                    });
                }
            }
            cursor = cell_end;
            previous_finalized = finalized;
        }
        out
    }
}
