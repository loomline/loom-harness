//! Viewport windowing, lazy cell hydration, and cache eviction for [`Transcript`].

use ratatui::text::Line;

use crate::theme::Theme;

use super::render::CellRenderContext;
use super::{RenderOptions, Transcript, TranscriptRow, Viewport};

/// Transcripts with more than this many cells use lazy viewport rendering.
const LAZY_RENDER_THRESHOLD: usize = 64;
/// Maximum number of cells retaining cached lines when lazy rendering is active.
const MAX_CACHED_CELLS: usize = 128;
/// Number of extra viewport heights rendered above and below the visible window.
const VIEWPORT_BUFFER_SCREENS: usize = 2;

impl Transcript {
    /// Render the visible viewport rows with cell identity and finalization metadata.
    ///
    /// Each cell's cached lines are ensured for `(width, theme, options)`;
    /// non-empty cells are separated by one blank separator row. Exactly the
    /// viewport rows are returned (fewer when the document is shorter); the
    /// caller pads. Following the tail shows the last `height` rows, otherwise
    /// the stored top offset is clamped to the document bounds. Separator rows
    /// are finalized only when both neighboring cells are finalized.
    pub fn render_rows(
        &mut self,
        width: usize,
        height: usize,
        theme: &Theme,
        options: RenderOptions,
    ) -> Vec<TranscriptRow> {
        let width = width.max(1);
        self.last_render_theme = *theme;
        let use_lazy = self.cells.len() > LAZY_RENDER_THRESHOLD;
        let (total, start, end, win_start, win_end) = if use_lazy {
            self.prepare_lazy_viewport(width, height, theme, options)
        } else {
            self.prepare_eager_viewport(width, height, theme, options)
        };
        let mut out = Vec::new();
        self.top_anchor = None;
        if end <= start {
            return out;
        }
        let mut cursor = 0usize;
        let mut first = true;
        let mut previous_finalized = false;
        let mut first_visible_idx: Option<usize> = None;
        let mut last_visible_idx: Option<usize> = None;
        for (cell_idx, cell) in self.cells.iter().enumerate() {
            let cell_len = if use_lazy && !cell.has_cache() {
                cell.display_height()
            } else {
                cell.cached_lines().len()
            };
            if cell_len == 0 {
                continue;
            }
            let finalized = cell.is_finalized();
            let cell_id = cell.id();
            if !first {
                if cursor >= start && cursor < end {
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
            first = false;
            let cell_start = cursor;
            let cell_end = cell_start + cell_len;
            let from = start.max(cell_start);
            let to = end.min(cell_end);
            if from < to {
                if first_visible_idx.is_none() {
                    first_visible_idx = Some(cell_idx);
                }
                last_visible_idx = Some(cell_idx);
                let lines = cell.cached_lines();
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
            if cursor >= end {
                break;
            }
        }
        let _ = total;
        self.top_anchor = out.first().and_then(|first| match first.cell_id {
            Some(id) => Some((id, first.line_index.unwrap_or(0), false)),
            None => out.iter().find_map(|row| {
                row.cell_id
                    .map(|id| (id, row.line_index.unwrap_or(0), true))
            }),
        });
        if use_lazy {
            self.evict_offscreen_caches(win_start, win_end, first_visible_idx, last_visible_idx);
        }
        out
    }

    fn prepare_eager_viewport(
        &mut self,
        width: usize,
        height: usize,
        theme: &Theme,
        options: RenderOptions,
    ) -> (usize, usize, usize, usize, usize) {
        let spinner_tick = self.spinner_tick;
        let cell_options: Vec<RenderOptions> = self
            .cells
            .iter()
            .map(|cell| self.effective_options_for_cell(cell, options))
            .collect();
        let renderers = &self.tool_renderers;
        let descriptors = &self.render_descriptors;
        let markdown_transforms = &self.markdown_transforms;
        for (cell, opts) in self.cells.iter_mut().zip(cell_options) {
            cell.ensure_lines(
                width,
                &CellRenderContext {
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
        let mut nonempty_cells = 0usize;
        let mut target_row: Option<usize> = None;
        for cell in &self.cells {
            let len = cell.cached_lines().len();
            if len == 0 {
                continue;
            }
            if nonempty_cells > 0 {
                total += 1;
            }
            let cell_start = total;
            total += len;
            if let Some(target) = self.pending_scroll.as_ref()
                && cell.id() == target.cell_id
            {
                let row = cell_start + target.resolve_line(cell.cached_lines(), width);
                target_row = Some(if target.before {
                    row.saturating_sub(1)
                } else {
                    row
                });
            }
            nonempty_cells += 1;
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
        let start = if self.follow {
            max_top
        } else {
            self.top.min(max_top)
        };
        self.top = start;
        if self.follow {
            self.unseen_output = false;
        }
        let end = start.saturating_add(height).min(total);
        self.viewport = Viewport {
            width,
            height,
            total,
        };
        (total, start, end, 0, total)
    }

    fn compute_cell_spans(&self) -> (usize, Vec<(usize, usize)>) {
        let mut total = 0usize;
        let mut nonempty = 0usize;
        let mut spans = Vec::with_capacity(self.cells.len());
        for cell in &self.cells {
            let len = cell.display_height();
            if len == 0 {
                spans.push((total, total));
                continue;
            }
            if nonempty > 0 {
                total += 1;
            }
            let start = total;
            total += len;
            spans.push((start, total));
            nonempty += 1;
        }
        (total, spans)
    }

    /// Ensure every cell in the half-open index range `start_idx..end_idx` has
    /// cached rendered lines for `(width, theme, options)`.
    ///
    /// Indices are clamped to the current cell list length. Unlike
    /// [`Self::render_rows`], this does not evict other cached cells, so
    /// callers copying across evicted/offscreen cells can hydrate the entire
    /// selection range before extracting text.
    pub fn ensure_cell_range(
        &mut self,
        start_idx: usize,
        end_idx: usize,
        width: u16,
        theme: &Theme,
        options: RenderOptions,
    ) {
        let len = self.cells.len();
        let end = end_idx.min(len);
        let start = start_idx.min(end);
        let width = usize::from(width.max(1));
        for idx in start..end {
            self.ensure_cell_at(idx, width, theme, options);
        }
    }

    /// Ensure all cells spanned by `selection` are cached at the last rendered
    /// width and theme so text extraction never drops evicted/uncached cells.
    pub(crate) fn ensure_selection_cells(
        &mut self,
        selection: &crate::selection::TranscriptSelection,
        fallback_width: usize,
        options: RenderOptions,
    ) {
        let Some((start, end)) = selection.ordered(self) else {
            return;
        };
        let Some(start_idx) = self.cells.iter().position(|c| c.id() == start.cell_id) else {
            return;
        };
        let Some(end_idx) = self.cells.iter().position(|c| c.id() == end.cell_id) else {
            return;
        };
        let width = if self.viewport.width > 0 {
            self.viewport.width
        } else {
            fallback_width.max(1)
        }
        .min(usize::from(u16::MAX)) as u16;
        let theme = self.last_render_theme;
        self.ensure_cell_range(start_idx, end_idx + 1, width, &theme, options);
    }

    /// Ensure a single cell at `index` is cached at the last rendered width and
    /// theme (used when keyboard select mode steps onto an evicted cell).
    pub(crate) fn ensure_cell_for_select(
        &mut self,
        index: usize,
        fallback_width: usize,
        options: RenderOptions,
    ) {
        if index >= self.cells.len() {
            return;
        }
        let width = if self.viewport.width > 0 {
            self.viewport.width
        } else {
            fallback_width.max(1)
        };
        let theme = self.last_render_theme;
        self.ensure_cell_at(index, width, &theme, options);
    }

    fn ensure_cell_at(
        &mut self,
        index: usize,
        width: usize,
        theme: &Theme,
        options: RenderOptions,
    ) -> bool {
        let opts = self.effective_options_for_cell(&self.cells[index], options);
        if self.cells[index].is_cached_for(width, theme, opts) {
            return false;
        }
        let spinner_tick = self.spinner_tick;
        let renderers = &self.tool_renderers;
        let descriptors = &self.render_descriptors;
        let markdown_transforms = &self.markdown_transforms;
        self.cells[index].ensure_lines(
            width,
            &CellRenderContext {
                theme,
                options: opts,
                spinner_tick,
                renderers,
                descriptors,
                markdown_transforms,
            },
        );
        true
    }

    fn prepare_lazy_viewport(
        &mut self,
        width: usize,
        height: usize,
        theme: &Theme,
        options: RenderOptions,
    ) -> (usize, usize, usize, usize, usize) {
        let buffer = height.max(1).saturating_mul(VIEWPORT_BUFFER_SCREENS);

        let pending_target = if let Some(target_id) =
            self.pending_scroll.as_ref().map(|t| t.cell_id)
            && let Some(target_idx) = self.cells.iter().position(|c| c.id() == target_id)
        {
            self.ensure_cell_at(target_idx, width, theme, options);
            let target = self.pending_scroll.take().expect("checked above");
            let (total, spans) = self.compute_cell_spans();
            let (cell_start, cell_end) = spans[target_idx];
            if cell_end > cell_start {
                let row =
                    cell_start + target.resolve_line(self.cells[target_idx].cached_lines(), width);
                let resolved = if target.before {
                    row.saturating_sub(1)
                } else {
                    row
                };
                self.follow = false;
                let clamped_h = height.max(1);
                let max_top = total.saturating_sub(clamped_h);
                let desired = if target.center {
                    resolved.saturating_sub(clamped_h.saturating_sub(1) / 2)
                } else {
                    resolved
                };
                self.top = desired.min(max_top);
                Some((target_idx, target))
            } else {
                None
            }
        } else {
            self.pending_scroll = None;
            None
        };

        if self.follow {
            let need = height.saturating_add(buffer);
            let mut rendered = 0usize;
            let mut nonempty = 0usize;
            for idx in (0..self.cells.len()).rev() {
                self.ensure_cell_at(idx, width, theme, options);
                let len = self.cells[idx].cached_lines().len();
                if len == 0 {
                    continue;
                }
                if nonempty > 0 {
                    rendered += 1;
                }
                rendered += len;
                nonempty += 1;
                if rendered >= need {
                    break;
                }
            }
            let (total, _) = self.compute_cell_spans();
            let max_top = total.saturating_sub(height);
            self.top = max_top;
            self.unseen_output = false;
            self.viewport = Viewport {
                width,
                height,
                total,
            };
            let win_start = max_top.saturating_sub(buffer);
            return (total, max_top, total, win_start, total);
        }

        // Non-follow mode: render the active window + buffer and converge if
        // height updates shifted the visible range onto an uncached cell.
        // Whenever a cell strictly above `start` changes height, adjust
        // `self.top` by the delta so the visible anchor does not jump.
        let mut final_win_start = 0usize;
        let mut final_win_end = 0usize;
        for _ in 0..3 {
            let (total, spans) = self.compute_cell_spans();
            let max_top = total.saturating_sub(height);
            let start = self.top.min(max_top);
            let end = start.saturating_add(height).min(total);
            let win_start = start.saturating_sub(buffer);
            let win_end = end.saturating_add(buffer);
            let mut updated_any = false;
            let mut top_delta = 0isize;
            for (idx, &(cs, ce)) in spans.iter().enumerate() {
                if ce > cs && cs < win_end && ce > win_start {
                    let prev_h = ce - cs;
                    if self.ensure_cell_at(idx, width, theme, options) {
                        let new_h = self.cells[idx].cached_lines().len();
                        if new_h != prev_h {
                            updated_any = true;
                            if ce <= start {
                                top_delta += new_h as isize - prev_h as isize;
                            }
                        }
                    }
                }
            }
            if let Some((target_idx, ref target)) = pending_target {
                let (total, spans) = self.compute_cell_spans();
                let (cell_start, cell_end) = spans[target_idx];
                if cell_end > cell_start {
                    let row = cell_start
                        + target.resolve_line(self.cells[target_idx].cached_lines(), width);
                    let resolved = if target.before {
                        row.saturating_sub(1)
                    } else {
                        row
                    };
                    let clamped_h = height.max(1);
                    let max_top = total.saturating_sub(clamped_h);
                    let desired = if target.center {
                        resolved.saturating_sub(clamped_h.saturating_sub(1) / 2)
                    } else {
                        resolved
                    };
                    self.top = desired.min(max_top);
                }
            } else if top_delta != 0 {
                self.top = (start as isize + top_delta).max(0) as usize;
            }
            final_win_start = win_start;
            final_win_end = win_end;
            if !updated_any {
                break;
            }
        }
        // Loop until every cell intersecting `[final_start, final_end)` is
        // cached so `render_rows` never observes empty `cached_lines()`.
        let (final_total, final_start, final_end) = loop {
            let (total, spans) = self.compute_cell_spans();
            let max_top = total.saturating_sub(height);
            let start = self.top.min(max_top);
            let end = start.saturating_add(height).min(total);
            let mut ensured_any = false;
            let mut top_delta = 0isize;
            for (idx, &(cs, ce)) in spans.iter().enumerate() {
                if ce > cs && cs < end && ce > start {
                    let prev_h = ce - cs;
                    if self.ensure_cell_at(idx, width, theme, options) {
                        ensured_any = true;
                        let new_h = self.cells[idx].cached_lines().len();
                        if ce <= start && new_h != prev_h {
                            top_delta += new_h as isize - prev_h as isize;
                        }
                    }
                }
            }
            if !ensured_any {
                break (total, start, end);
            }
            self.top = (start as isize + top_delta).max(0) as usize;
        };
        self.top = final_start;
        self.viewport = Viewport {
            width,
            height,
            total: final_total,
        };
        final_win_start = final_start.saturating_sub(buffer).min(final_win_start);
        final_win_end = final_end.saturating_add(buffer).max(final_win_end);
        (
            final_total,
            final_start,
            final_end,
            final_win_start,
            final_win_end,
        )
    }

    fn evict_offscreen_caches(
        &mut self,
        win_start: usize,
        win_end: usize,
        first_visible_idx: Option<usize>,
        last_visible_idx: Option<usize>,
    ) {
        let mut cached_count = self.cells.iter().filter(|c| c.has_cache()).count();
        if cached_count <= MAX_CACHED_CELLS {
            return;
        }
        let (_, spans) = self.compute_cell_spans();
        let center = match (first_visible_idx, last_visible_idx) {
            (Some(a), Some(b)) => (a + b) / 2,
            _ if self.follow => self.cells.len().saturating_sub(1),
            _ => 0,
        };
        let mut candidates: Vec<(usize, usize)> = self
            .cells
            .iter()
            .enumerate()
            .filter(|(idx, cell)| {
                if !cell.has_cache() || !cell.is_finalized() {
                    return false;
                }
                let (cs, ce) = spans[*idx];
                !(ce > cs && cs < win_end && ce > win_start)
            })
            .map(|(idx, _)| (idx.abs_diff(center), idx))
            .collect();
        candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, idx) in candidates {
            if cached_count <= MAX_CACHED_CELLS {
                break;
            }
            self.cells[idx].evict_cache();
            cached_count -= 1;
        }
    }

    /// Render the visible viewport of the transcript.
    ///
    /// Each cell's cached lines are ensured for `(width, theme, options)`;
    /// non-empty cells are separated by one blank line. Exactly the viewport
    /// rows are returned (fewer when the document is shorter); the caller pads.
    /// Following the tail shows the last `height` rows, otherwise the stored top
    /// offset is clamped to the document bounds.
    pub fn render_visible(
        &mut self,
        width: usize,
        height: usize,
        theme: &Theme,
        options: RenderOptions,
    ) -> Vec<Line<'static>> {
        self.render_rows(width, height, theme, options)
            .into_iter()
            .map(|row| row.line)
            .collect()
    }
}
