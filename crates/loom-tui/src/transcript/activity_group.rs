//! Activity-group coalescing, running spinner/elapsed formatting, and
//! per-cell disclosure helpers for transcript cells.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::theme::Theme;
use crate::tool::{ToolGroupHint, ToolRendererRegistry, ToolStatus};
use crate::view::format::spinner_frame;
use crate::width::{sanitize_text, wrap_line};

use super::cell::{ActivityEntry, AssistantPart, Cell, CellId, CellKind, ToolCellData};
use super::descriptors::{self, RenderDescriptorMap};
use super::render_tool::{ToolRenderContext, render_tool_cell_lines};
use super::{RenderOptions, Transcript};

/// Maximum tool summaries displayed directly inside a collapsed activity group.
pub(super) const MAX_COLLAPSED_GROUP_ITEMS: usize = 3;
/// Minimum elapsed duration before showing a live elapsed timer next to a
/// running tool or activity group header.
const MIN_ELAPSED_DISPLAY: Duration = Duration::from_millis(100);

/// Format an elapsed duration concisely (`0.8s`, `1m 12s`).
pub(super) fn format_elapsed(duration: Duration) -> String {
    if duration < Duration::from_secs(60) {
        format!("{:.1}s", duration.as_secs_f64())
    } else {
        let total = duration.as_secs();
        let mins = total / 60;
        let secs = total % 60;
        format!("{mins}m {secs}s")
    }
}

/// Status glyph and style for a tool or activity group header.
pub(super) fn running_tool_marker(
    running: bool,
    is_error: bool,
    spinner_tick: u64,
    theme: &Theme,
) -> (String, Style) {
    if running {
        (format!("{} ", spinner_frame(spinner_tick)), theme.dim)
    } else if is_error {
        ("✗ ".to_string(), theme.error)
    } else {
        ("✓ ".to_string(), theme.success)
    }
}

/// Append a dim elapsed suffix to the first line of a running tool header once
/// enough time has elapsed to be meaningful.
pub(super) fn append_running_elapsed(
    lines: &mut [Line<'static>],
    started_at: Option<Instant>,
    status: ToolStatus,
    theme: &Theme,
) {
    if status != ToolStatus::Running {
        return;
    }
    let Some(at) = started_at else {
        return;
    };
    let elapsed = at.elapsed();
    if elapsed < MIN_ELAPSED_DISPLAY {
        return;
    }
    if let Some(first) = lines.first_mut() {
        first.spans.push(Span::styled(
            format!(" · {}", format_elapsed(elapsed)),
            theme.dim,
        ));
    }
}

/// Resolve a tool call's activity-group hint from its registered renderer or
/// matching declarative render descriptor.
pub(super) fn resolve_group_hint(
    name: &str,
    arguments: &Value,
    renderers: &ToolRendererRegistry,
    descriptors: &RenderDescriptorMap,
) -> Option<ToolGroupHint> {
    if let Some(hint) = renderers.resolve(name).activity_group(name, arguments) {
        return Some(hint);
    }
    let desc = descriptors::tool_render_descriptor(name, descriptors)?;
    let key = desc
        .group_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())?;
    let label = desc
        .group_label
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .unwrap_or(key);
    let item_summary = desc
        .title
        .as_deref()
        .or(desc.label.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
        .to_string();
    Some(ToolGroupHint {
        key: Cow::Owned(key.to_string()),
        active_label: Cow::Owned(label.to_string()),
        done_label: Cow::Owned(label.to_string()),
        item_summary,
    })
}

/// Build a [`ToolCellData`] from a standalone [`CellKind::Tool`] cell.
fn take_tool_data(kind: CellKind) -> Option<ToolCellData> {
    match kind {
        CellKind::Tool {
            call_id,
            name,
            arguments,
            output,
            live_output,
            progress,
            status,
            is_error,
            error_kind,
            duration_ms,
            started_at,
            truncated,
            structured_output,
            render_text,
        } => Some(ToolCellData {
            call_id,
            name,
            arguments,
            output,
            live_output,
            progress,
            status,
            is_error,
            error_kind,
            duration_ms,
            started_at,
            truncated,
            structured_output,
            render_text,
        }),
        _ => None,
    }
}

/// Returns absorbed thinking text if `cell` is a finalized assistant cell
/// containing only thinking/whitespace parts. Returns `None` if it has visible
/// text or is still streaming.
fn absorbable_thinking(cell: &Cell) -> Option<Option<String>> {
    if !cell.is_finalized() {
        return None;
    }
    let CellKind::Assistant { parts, .. } = cell.kind() else {
        return None;
    };
    let mut thinking_chunks = Vec::new();
    for part in parts {
        match part {
            AssistantPart::Text(text) if !text.trim().is_empty() => return None,
            AssistantPart::Thinking(text) if !text.trim().is_empty() => {
                thinking_chunks.push(text.trim());
            }
            _ => {}
        }
    }
    if thinking_chunks.is_empty() {
        Some(None)
    } else {
        Some(Some(thinking_chunks.join("\n\n")))
    }
}

fn cell_matches_group(
    cell: &Cell,
    group_key: &str,
    renderers: &ToolRendererRegistry,
    descriptors: &RenderDescriptorMap,
) -> bool {
    match cell.kind() {
        CellKind::ActivityGroup { group_key: key, .. } => key == group_key,
        CellKind::Tool {
            name, arguments, ..
        } => resolve_group_hint(name, arguments, renderers, descriptors)
            .is_some_and(|hint| hint.key == group_key),
        _ => false,
    }
}

/// Attempt to coalesce `tool` into the preceding activity group or matching
/// standalone tool cell (optionally absorbing an intervening finalized
/// thinking-only assistant cell).
pub(super) fn try_coalesce_tool(
    transcript: &mut Transcript,
    tool: ToolCellData,
    hint: ToolGroupHint,
) -> Option<usize> {
    let len = transcript.cells.len();
    if len == 0 {
        return None;
    }
    let last_idx = len - 1;
    let (target_idx, absorb_last) = if cell_matches_group(
        &transcript.cells[last_idx],
        &hint.key,
        transcript.tool_renderers(),
        &transcript.render_descriptors,
    ) {
        (last_idx, false)
    } else if len >= 2
        && transcript
            .active
            .as_ref()
            .is_none_or(|active| active.cell_index != last_idx)
        && absorbable_thinking(&transcript.cells[last_idx]).is_some()
        && cell_matches_group(
            &transcript.cells[last_idx - 1],
            &hint.key,
            transcript.tool_renderers(),
            &transcript.render_descriptors,
        )
    {
        (last_idx - 1, true)
    } else {
        return None;
    };

    if target_idx < transcript.committed_cell_count
        || (absorb_last && last_idx < transcript.committed_cell_count)
    {
        return None;
    }

    // Promote standalone Tool cell in place to preserve its CellId and index.
    if matches!(transcript.cells[target_idx].kind(), CellKind::Tool { .. }) {
        let placeholder = CellKind::Notice {
            text: String::new(),
            level: super::cell::NoticeLevel::Dim,
        };
        let old_kind = std::mem::replace(&mut transcript.cells[target_idx].kind, placeholder);
        let old_tool = take_tool_data(old_kind).expect("checked Tool variant");
        let old_hint = resolve_group_hint(
            &old_tool.name,
            &old_tool.arguments,
            transcript.tool_renderers(),
            &transcript.render_descriptors,
        );
        let old_summary = old_hint
            .as_ref()
            .map(|h| h.item_summary.clone())
            .unwrap_or_else(|| old_tool.name.clone());
        let old_started = old_tool.started_at;
        transcript.cells[target_idx].kind = CellKind::ActivityGroup {
            group_key: hint.key.to_string(),
            active_label: hint.active_label.to_string(),
            done_label: hint.done_label.to_string(),
            entries: vec![ActivityEntry::Tool {
                item_summary: old_summary,
                tool: Box::new(old_tool),
            }],
            started_at: old_started,
        };
    }

    let absorbed = if absorb_last {
        let removed = transcript.cells.pop().expect("checked last index");
        absorbable_thinking(&removed).flatten()
    } else {
        None
    };

    let cell = &mut transcript.cells[target_idx];
    if let CellKind::ActivityGroup {
        entries,
        started_at,
        ..
    } = &mut cell.kind
    {
        if let Some(thinking) = absorbed {
            entries.push(ActivityEntry::AbsorbedThinking(thinking));
        }
        if started_at.is_none() {
            *started_at = tool.started_at;
        }
        entries.push(ActivityEntry::Tool {
            item_summary: hint.item_summary,
            tool: Box::new(tool),
        });
    }
    update_group_state(cell);
    Some(target_idx)
}

/// Recompute a group's finalized flag and earliest running timestamp after an
/// entry mutates.
pub(super) fn update_group_state(cell: &mut Cell) {
    if let CellKind::ActivityGroup {
        entries,
        started_at,
        ..
    } = &mut cell.kind
    {
        let mut earliest_running: Option<Instant> = None;
        let mut all_done = true;
        for entry in entries.iter() {
            if let ActivityEntry::Tool { tool, .. } = entry
                && tool.status == ToolStatus::Running
            {
                all_done = false;
                if let Some(at) = tool.started_at {
                    earliest_running = Some(earliest_running.map_or(at, |current| current.min(at)));
                }
            }
        }
        *started_at = if all_done { None } else { earliest_running };
        cell.set_finalized(all_done);
    }
    cell.invalidate();
}

/// Find a mutable tool entry inside an [`CellKind::ActivityGroup`] by call id.
pub(super) fn group_tool_mut<'a>(
    entries: &'a mut [ActivityEntry],
    call_id: &str,
) -> Option<(&'a mut String, &'a mut ToolCellData)> {
    for entry in entries {
        if let ActivityEntry::Tool { item_summary, tool } = entry
            && tool.call_id == call_id
        {
            return Some((item_summary, tool));
        }
    }
    None
}

pub(super) struct ActivityGroupRender<'a> {
    pub(super) active_label: &'a str,
    pub(super) done_label: &'a str,
    pub(super) entries: &'a [ActivityEntry],
    pub(super) started_at: Option<Instant>,
    pub(super) expanded: bool,
    pub(super) diff_layout: crate::diff::DiffLayout,
    pub(super) spinner_tick: u64,
    pub(super) theme: &'a Theme,
    pub(super) width: usize,
    pub(super) renderers: &'a ToolRendererRegistry,
    pub(super) descriptors: &'a RenderDescriptorMap,
}

/// Render a collapsed or expanded [`CellKind::ActivityGroup`].
pub(super) fn render_activity_group(render: ActivityGroupRender<'_>) -> Vec<Line<'static>> {
    let ActivityGroupRender {
        active_label,
        done_label,
        entries,
        started_at,
        expanded,
        diff_layout,
        spinner_tick,
        theme,
        width,
        renderers,
        descriptors,
    } = render;
    let mut tool_indices = Vec::new();
    let mut any_running = false;
    let mut any_error = false;
    let mut total_ms: Option<u64> = None;
    for (idx, entry) in entries.iter().enumerate() {
        if let ActivityEntry::Tool { tool, .. } = entry {
            tool_indices.push(idx);
            if tool.status == ToolStatus::Running {
                any_running = true;
            }
            if tool.is_error {
                any_error = true;
            }
            if let Some(ms) = tool.duration_ms {
                total_ms = Some(total_ms.unwrap_or(0).saturating_add(ms));
            }
        }
    }
    let tool_count = tool_indices.len();
    let (marker, marker_style) = running_tool_marker(any_running, any_error, spinner_tick, theme);
    let label = if any_running {
        active_label
    } else {
        done_label
    };
    let noun = if tool_count == 1 { "call" } else { "calls" };
    let elapsed = if any_running {
        started_at.and_then(|at| {
            let e = at.elapsed();
            (e >= MIN_ELAPSED_DISPLAY).then(|| format_elapsed(e))
        })
    } else {
        total_ms.map(|ms| format_elapsed(Duration::from_millis(ms)))
    };
    let meta = match elapsed {
        Some(elapsed) => format!(" ({tool_count} {noun} · {elapsed})"),
        None => format!(" ({tool_count} {noun})"),
    };
    let header_line = Line::from(vec![
        Span::styled(marker, marker_style),
        Span::styled(sanitize_text(label), theme.tool),
        Span::styled(meta, theme.dim),
    ]);
    let mut out = wrap_line(header_line, width);

    if !expanded {
        let shown = select_collapsed_indices(entries, &tool_indices);
        for idx in shown {
            if let ActivityEntry::Tool {
                item_summary, tool, ..
            } = &entries[idx]
            {
                let summary_style = if tool.is_error {
                    theme.error
                } else {
                    theme.dim
                };
                let text = format!("  └ {}", sanitize_text(item_summary));
                out.extend(wrap_line(
                    Line::from(Span::styled(text, summary_style)),
                    width,
                ));
            }
        }
        let hidden = tool_count.saturating_sub(MAX_COLLAPSED_GROUP_ITEMS);
        if hidden > 0 {
            let more = format!("  └ … +{hidden} more (click or Ctrl+O to expand)");
            out.extend(wrap_line(Line::from(Span::styled(more, theme.dim)), width));
        }
        return out;
    }

    let inner = width.saturating_sub(2).max(1);
    for entry in entries {
        match entry {
            ActivityEntry::AbsorbedThinking(thinking) => {
                let cleaned = sanitize_text(thinking);
                if cleaned.trim().is_empty() {
                    continue;
                }
                let lines = wrap_line(
                    Line::from(vec![
                        Span::styled("▸ ".to_string(), theme.thinking),
                        Span::styled(cleaned, theme.thinking),
                    ]),
                    inner,
                );
                out.extend(indent_lines(lines));
            }
            ActivityEntry::Tool { tool, .. } => {
                let lines = render_tool_cell_lines(
                    tool,
                    diff_layout,
                    &ToolRenderContext {
                        expanded: true,
                        spinner_tick,
                        theme,
                        width: inner,
                        renderers,
                        descriptors,
                    },
                );
                let bounded: Vec<Line<'static>> = lines
                    .into_iter()
                    .flat_map(|line| {
                        let line_w: usize = line
                            .spans
                            .iter()
                            .map(|span| crate::width::display_width(span.content.as_ref()))
                            .sum();
                        if line_w <= inner {
                            vec![line]
                        } else {
                            wrap_line(line, inner)
                        }
                    })
                    .collect();
                out.extend(indent_lines(bounded));
            }
        }
    }
    out
}

fn select_collapsed_indices(entries: &[ActivityEntry], tool_indices: &[usize]) -> Vec<usize> {
    if tool_indices.len() <= MAX_COLLAPSED_GROUP_ITEMS {
        return tool_indices.to_vec();
    }
    let running: Vec<usize> = tool_indices
        .iter()
        .copied()
        .filter(|&idx| {
            matches!(
                &entries[idx],
                ActivityEntry::Tool { tool, .. } if tool.status == ToolStatus::Running
            )
        })
        .collect();
    if running.len() >= MAX_COLLAPSED_GROUP_ITEMS {
        let start = running.len() - MAX_COLLAPSED_GROUP_ITEMS;
        return running[start..].to_vec();
    }
    let remaining = MAX_COLLAPSED_GROUP_ITEMS - running.len();
    let mut non_running: Vec<usize> = tool_indices
        .iter()
        .copied()
        .filter(|idx| !running.contains(idx))
        .collect();
    let nr_start = non_running.len().saturating_sub(remaining);
    let mut selected = running;
    selected.extend(non_running.drain(nr_start..));
    selected.sort_unstable();
    selected
}

fn indent_lines(lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|mut line| {
            let mut spans = Vec::with_capacity(line.spans.len() + 1);
            spans.push(Span::raw("  "));
            spans.extend(line.spans);
            line.spans = spans;
            line
        })
        .collect()
}

/// Render a collapsed placeholder line for a summary cell.
pub(super) fn render_collapsed_summary(
    header: &str,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let text = format!("{header} (click or Alt+E to expand)");
    wrap_line(
        Line::from(Span::styled(text, theme.dim)).style(theme.dim),
        width,
    )
}

impl Transcript {
    /// Update the spinner animation tick, invalidating only cells with running
    /// tools or activity groups so static history stays cached.
    pub fn set_spinner_tick(&mut self, tick: u64) {
        if self.spinner_tick == tick {
            return;
        }
        self.spinner_tick = tick;
        for cell in &mut self.cells {
            if cell.is_running_tool() {
                cell.invalidate();
            }
        }
    }

    /// Current spinner animation tick used for running tool headers.
    pub fn spinner_tick(&self) -> u64 {
        self.spinner_tick
    }

    /// Per-cell expand/collapse override, if set.
    pub fn cell_expanded_override(&self, id: CellId) -> Option<bool> {
        self.expanded_overrides.get(&id).copied()
    }

    /// Explicitly override expansion state for a single cell and invalidate it.
    pub fn set_cell_expanded(&mut self, id: CellId, expanded: bool) {
        self.expanded_overrides.insert(id, expanded);
        if let Some(cell) = self.cells.iter_mut().find(|cell| cell.id() == id) {
            cell.invalidate();
        }
    }

    /// Whether `id` references a cell supporting per-block disclosure.
    pub fn is_cell_collapsible(&self, id: CellId) -> bool {
        let Some(cell) = self.cell(id) else {
            return false;
        };
        match cell.kind() {
            CellKind::Tool { .. } | CellKind::ActivityGroup { .. } => true,
            CellKind::Assistant { parts, .. } => parts
                .iter()
                .any(|part| matches!(part, AssistantPart::Thinking(t) if !t.trim().is_empty())),
            CellKind::CompactionSummary { text, .. } | CellKind::BranchSummary { text, .. } => {
                !text.trim().is_empty()
            }
            CellKind::CustomItem { text, .. } => text.trim_end_matches('\n').lines().count() > 1,
            _ => false,
        }
    }

    /// Whether clicking `(cell_id, line_index)` hits a collapsible cell header.
    pub(crate) fn is_collapsible_header_line(&self, id: CellId, line_index: usize) -> bool {
        let Some(cell) = self.cell(id) else {
            return false;
        };
        if !self.is_cell_collapsible(id) {
            return false;
        }
        match cell.kind() {
            CellKind::Tool { .. }
            | CellKind::ActivityGroup { .. }
            | CellKind::CompactionSummary { .. }
            | CellKind::BranchSummary { .. }
            | CellKind::CustomItem { .. } => line_index == 0,
            CellKind::Assistant { .. } => cell.cached_lines().get(line_index).is_some_and(|line| {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                text.starts_with("▸ ")
            }),
            _ => false,
        }
    }

    /// Most recent collapsible cell in transcript order.
    pub fn last_collapsible_cell(&self) -> Option<CellId> {
        self.cells
            .iter()
            .rev()
            .find(|cell| self.is_cell_collapsible(cell.id()))
            .map(Cell::id)
    }

    /// Toggle expansion for a single cell relative to `base` options.
    ///
    /// Returns the new effective expansion state, or `None` when the cell is
    /// not collapsible.
    pub fn toggle_cell_expanded(&mut self, id: CellId, base: RenderOptions) -> Option<bool> {
        let cell = self.cell(id)?;
        if !self.is_cell_collapsible(id) {
            return None;
        }
        let current = match cell.kind() {
            CellKind::Tool { .. }
            | CellKind::ActivityGroup { .. }
            | CellKind::CustomItem { .. } => self
                .expanded_overrides
                .get(&id)
                .copied()
                .unwrap_or(base.tools_expanded),
            CellKind::Assistant { .. } => self
                .expanded_overrides
                .get(&id)
                .copied()
                .unwrap_or(base.thinking_visible),
            CellKind::CompactionSummary { .. } | CellKind::BranchSummary { .. } => {
                self.expanded_overrides.get(&id).copied().unwrap_or(true)
            }
            _ => return None,
        };
        let next = !current;
        self.set_cell_expanded(id, next);
        Some(next)
    }

    /// Clear per-cell overrides for tool and activity-group cells so a global
    /// tool toggle applies uniformly.
    pub fn clear_tool_overrides(&mut self) {
        let ids: Vec<CellId> = self
            .cells
            .iter()
            .filter(|cell| {
                matches!(
                    cell.kind(),
                    CellKind::Tool { .. }
                        | CellKind::ActivityGroup { .. }
                        | CellKind::CustomItem { .. }
                )
            })
            .map(Cell::id)
            .collect();
        for id in ids {
            if self.expanded_overrides.remove(&id).is_some()
                && let Some(cell) = self.cells.iter_mut().find(|cell| cell.id() == id)
            {
                cell.invalidate();
            }
        }
    }

    /// Clear per-cell overrides for assistant thinking cells so a global
    /// thinking toggle applies uniformly.
    pub fn clear_thinking_overrides(&mut self) {
        let ids: Vec<CellId> = self
            .cells
            .iter()
            .filter(|cell| matches!(cell.kind(), CellKind::Assistant { .. }))
            .map(Cell::id)
            .collect();
        for id in ids {
            if self.expanded_overrides.remove(&id).is_some()
                && let Some(cell) = self.cells.iter_mut().find(|cell| cell.id() == id)
            {
                cell.invalidate();
            }
        }
    }

    /// Resolve effective [`RenderOptions`] for `cell` by applying any
    /// per-cell disclosure override over `base`.
    pub(super) fn effective_options_for_cell(
        &self,
        cell: &Cell,
        base: RenderOptions,
    ) -> RenderOptions {
        match cell.kind() {
            CellKind::CompactionSummary { .. } | CellKind::BranchSummary { .. } => RenderOptions {
                tools_expanded: self
                    .expanded_overrides
                    .get(&cell.id())
                    .copied()
                    .unwrap_or(true),
                ..base
            },
            CellKind::Tool { .. }
            | CellKind::ActivityGroup { .. }
            | CellKind::CustomItem { .. } => {
                match self.expanded_overrides.get(&cell.id()).copied() {
                    Some(override_val) => RenderOptions {
                        tools_expanded: override_val,
                        ..base
                    },
                    None => base,
                }
            }
            CellKind::Assistant { .. } => match self.expanded_overrides.get(&cell.id()).copied() {
                Some(override_val) => RenderOptions {
                    thinking_visible: override_val,
                    ..base
                },
                None => base,
            },
            _ => base,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_entry(call_id: &str, status: ToolStatus) -> ActivityEntry {
        ActivityEntry::Tool {
            item_summary: call_id.to_string(),
            tool: Box::new(ToolCellData {
                call_id: call_id.to_string(),
                name: "cmd".to_string(),
                arguments: Value::Null,
                output: String::new(),
                live_output: None,
                progress: None,
                status,
                is_error: false,
                error_kind: None,
                duration_ms: None,
                started_at: None,
                truncated: None,
                structured_output: None,
                render_text: None,
            }),
        }
    }

    #[test]
    fn collapsed_group_keeps_running_tool_plus_most_recent_completed() {
        let entries = vec![
            tool_entry("t0", ToolStatus::Running),
            tool_entry("t1", ToolStatus::Done),
            tool_entry("t2", ToolStatus::Done),
            tool_entry("t3", ToolStatus::Done),
            tool_entry("t4", ToolStatus::Done),
        ];
        let tool_indices = vec![0, 1, 2, 3, 4];
        assert_eq!(
            select_collapsed_indices(&entries, &tool_indices),
            vec![0, 3, 4]
        );
    }
}
