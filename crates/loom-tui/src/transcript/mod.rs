//! Transcript document model for the terminal UI.
//!
//! A [`Transcript`] owns ordered display cells derived from protocol snapshots
//! and live `session/event` notifications, plus streaming state and viewport
//! scroll state. Cells cache their rendered lines per width, theme, and
//! [`RenderOptions`]; the viewport renderer clones only the visible window.

mod activity_group;
mod cell;
mod descriptors;
mod error_card;
mod events;
mod history;
mod inline;
mod items;
mod live_output;
pub mod media;
#[cfg(test)]
mod regression_tests;
mod render;
mod render_items;
mod render_tool;
mod reveal;
mod tool_events;
mod view;
mod viewport;

pub use cell::{
    ActivityEntry, AssistantPart, Cell, CellId, CellKind, NoticeLevel, RenderOptions, ToolCellData,
};
pub(crate) use error_card::{plain_error_cell, remediation_for_error_kind};
pub use items::{TranscriptItem, TranscriptItemRenderer, TranscriptItemRendererRegistry};
pub use media::{
    DecodedToolImage, ToolImageRef, ToolImageSource, TranscriptImageCache, cell_size_for_pixels,
    extract_tool_image_refs,
};
pub use render_tool::{DEFAULT_INLINE_IMAGE_PLACEHOLDER_ROWS, render_image_placeholder_rows};
pub use reveal::StreamingRevealMode;
pub use view::TranscriptRow;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};

use loom_app_client::{ArtifactRef, ContentBlock, MediaKind, Message, Role};
use loom_protocol::ui_descriptors::{UiRenderDescriptor, UiRenderKind};
use loom_protocol::{SessionEvent, Snapshot, TruncatedOutput};
use serde_json::Value;

use crate::markdown::{MarkdownCache, MarkdownTransformPipeline};
use crate::tool::{ToolRendererRegistry, ToolStatus};
use crate::width::sanitize_text;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PartKind {
    Text,
    Thinking,
}

/// Block-index slot mapping a streaming block index to an assistant part or
/// pending tool call.
#[derive(Debug, Clone)]
pub(super) enum BlockSlot {
    Empty,
    Part {
        kind: PartKind,
        index: usize,
    },
    ToolCall {
        call_id: String,
        args_bytes: usize,
        preview: String,
    },
}

#[derive(Debug)]
pub(super) struct ActiveMessage {
    pub(super) message_id: String,
    pub(super) cell_index: usize,
    pub(super) blocks: Vec<BlockSlot>,
}

/// Metrics captured by the most recent viewport render.
#[derive(Debug, Clone, Copy, Default)]
struct Viewport {
    width: usize,
    height: usize,
    total: usize,
}

static NEXT_TRANSCRIPT_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> u64 {
    NEXT_TRANSCRIPT_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// How a [`ScrollTarget`] locates its destination row once cell lines are
/// rendered at the active viewport width and render options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ScrollLineHint {
    Line(usize),
    SearchMatch {
        query: String,
        case_sensitive: bool,
        ordinal_in_cell: usize,
        fallback_line: usize,
    },
}

/// Requested viewport adjustment resolved on the next render once cell rows
/// are known for the current width and render options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ScrollTarget {
    pub(super) cell_id: CellId,
    pub(super) hint: ScrollLineHint,
    pub(super) center: bool,
    pub(super) before: bool,
}

impl ScrollTarget {
    pub(super) fn resolve_line(&self, lines: &[ratatui::text::Line<'_>], width: usize) -> usize {
        let max_line = lines.len().saturating_sub(1);
        let line_index = match &self.hint {
            ScrollLineHint::Line(index) => *index,
            ScrollLineHint::SearchMatch {
                query,
                case_sensitive,
                ordinal_in_cell,
                fallback_line,
            } => crate::view::search::rendered_match_line(
                lines,
                Some(width),
                query,
                *case_sensitive,
                *ordinal_in_cell,
            )
            .unwrap_or(*fallback_line),
        };
        line_index.min(max_line)
    }
}

/// Ordered transcript cells plus streaming and viewport scroll state.
///
/// The transcript starts in follow-tail mode. Scrolling up leaves follow mode;
/// new content while not following sets the unseen-output marker and keeps the
/// current top offset stable. Rendering only clamps that offset when the
/// document shrinks and never jumps back to the tail on its own.
#[derive(Debug)]
pub struct Transcript {
    pub(super) cells: Vec<Cell>,
    pub(super) tool_cells: HashMap<String, usize>,
    pub(super) tool_images: HashMap<String, Vec<media::ToolImageRef>>,
    pub(super) image_cache: media::TranscriptImageCache,
    pub(super) active: Option<ActiveMessage>,
    /// Index of the latest in-flight compaction timeline cell updated in place.
    pub(super) active_compaction_cell: Option<usize>,
    next_cell_id: u64,
    follow: bool,
    top: usize,
    unseen_output: bool,
    viewport: Viewport,
    generation: u64,
    pub(super) pending_scroll: Option<ScrollTarget>,
    top_anchor: Option<(CellId, usize, bool)>,
    pub(super) render_descriptors: BTreeMap<(String, UiRenderKind, String), UiRenderDescriptor>,
    pub(super) tool_renderers: ToolRendererRegistry,
    pub(super) item_renderers: TranscriptItemRendererRegistry,
    pub(super) markdown_transforms: MarkdownTransformPipeline,
    pub(super) reveal: reveal::RevealBuffer,
    pub(super) reveal_mode: StreamingRevealMode,
    pub(super) spinner_tick: u64,
    pub(super) expanded_overrides: HashMap<CellId, bool>,
    /// Number of leading cells already committed to inline scrollback.
    pub(super) committed_cell_count: usize,
    /// Theme used by the most recent render pass, reused when ensuring
    /// evicted/uncached cells for copy extraction or keyboard select mode.
    pub(super) last_render_theme: crate::theme::Theme,
}

impl Transcript {
    /// Create an empty transcript following the tail.
    pub fn new() -> Self {
        Self {
            cells: Vec::new(),
            tool_cells: HashMap::new(),
            tool_images: HashMap::new(),
            image_cache: media::TranscriptImageCache::with_defaults(),
            active: None,
            active_compaction_cell: None,
            next_cell_id: 0,
            follow: true,
            top: 0,
            unseen_output: false,
            viewport: Viewport::default(),
            generation: next_generation(),
            pending_scroll: None,
            top_anchor: None,
            render_descriptors: BTreeMap::new(),
            tool_renderers: ToolRendererRegistry::new(),
            item_renderers: TranscriptItemRendererRegistry::new(),
            markdown_transforms: MarkdownTransformPipeline::new(),
            reveal: reveal::RevealBuffer::default(),
            reveal_mode: StreamingRevealMode::default(),
            spinner_tick: 0,
            expanded_overrides: HashMap::new(),
            committed_cell_count: 0,
            last_render_theme: crate::theme::Theme::dark(),
        }
    }

    /// Reconstruct a transcript from a protocol session snapshot.
    pub fn from_snapshot(snapshot: &Snapshot) -> Self {
        Self::from_snapshot_with_render_descriptors(snapshot, BTreeMap::new())
    }

    /// Reconstruct a transcript from a snapshot with host item renderers
    /// installed before cells are classified.
    pub fn from_snapshot_with_item_renderers(
        snapshot: &Snapshot,
        item_renderers: TranscriptItemRendererRegistry,
    ) -> Self {
        let mut transcript = Self::new();
        transcript.item_renderers = item_renderers;
        transcript.replace_snapshot(snapshot);
        transcript
    }

    /// Reconstruct a transcript from a snapshot with host item renderers and
    /// render descriptors installed before cells are classified.
    pub fn from_snapshot_with_renderers(
        snapshot: &Snapshot,
        item_renderers: TranscriptItemRendererRegistry,
        render_descriptors: BTreeMap<(String, UiRenderKind, String), UiRenderDescriptor>,
    ) -> Self {
        let mut transcript = Self::new();
        transcript.item_renderers = item_renderers;
        transcript.render_descriptors = render_descriptors;
        transcript.replace_snapshot(snapshot);
        transcript
    }

    /// Reconstruct a transcript using declarative render descriptors.
    pub fn from_snapshot_with_render_descriptors(
        snapshot: &Snapshot,
        render_descriptors: BTreeMap<(String, UiRenderKind, String), UiRenderDescriptor>,
    ) -> Self {
        let mut transcript = Self::new();
        transcript.render_descriptors = render_descriptors;
        transcript.replace_snapshot(snapshot);
        transcript
    }

    /// Access the host tool renderer registry.
    pub fn tool_renderers(&self) -> &ToolRendererRegistry {
        &self.tool_renderers
    }

    /// Replace the host tool renderer registry and invalidate cached cells.
    pub fn set_tool_renderers(&mut self, renderers: ToolRendererRegistry) {
        if self.tool_renderers == renderers {
            return;
        }
        self.tool_renderers = renderers;
        for cell in &mut self.cells {
            cell.invalidate();
        }
    }

    /// Builder form of [`Self::set_tool_renderers`].
    pub fn with_tool_renderers(mut self, renderers: ToolRendererRegistry) -> Self {
        self.set_tool_renderers(renderers);
        self
    }

    /// Access the host transcript item renderer registry.
    pub fn item_renderers(&self) -> &TranscriptItemRendererRegistry {
        &self.item_renderers
    }

    /// Replace the host transcript item renderer registry.
    pub fn set_item_renderers(&mut self, renderers: TranscriptItemRendererRegistry) {
        if self.item_renderers == renderers {
            return;
        }
        self.item_renderers = renderers;
    }

    /// Builder form of [`Self::set_item_renderers`].
    pub fn with_item_renderers(mut self, renderers: TranscriptItemRendererRegistry) -> Self {
        self.item_renderers = renderers;
        self
    }

    /// Access the display-only Markdown transform pipeline.
    pub fn markdown_transforms(&self) -> &MarkdownTransformPipeline {
        &self.markdown_transforms
    }

    /// Replace the display-only Markdown transform pipeline and invalidate cached cells.
    pub fn set_markdown_transforms(&mut self, transforms: MarkdownTransformPipeline) {
        if self.markdown_transforms == transforms {
            return;
        }
        self.markdown_transforms = transforms;
        for cell in &mut self.cells {
            cell.invalidate();
        }
    }

    /// Builder form of [`Self::set_markdown_transforms`].
    pub fn with_markdown_transforms(mut self, transforms: MarkdownTransformPipeline) -> Self {
        self.set_markdown_transforms(transforms);
        self
    }

    /// Replace render descriptors and refresh matching transcript cells.
    pub fn set_render_descriptors(
        &mut self,
        render_descriptors: BTreeMap<(String, UiRenderKind, String), UiRenderDescriptor>,
    ) {
        descriptors::set_render_descriptors(self, render_descriptors);
    }

    /// Replace the transcript contents from a snapshot.
    ///
    /// The scroll state resets to following the tail with the unseen marker
    /// cleared; the stored viewport width and height stay for scrolling until
    /// the next render. Entry ids, session info, and pending interactions are
    /// ignored.
    pub fn replace_snapshot(&mut self, snapshot: &Snapshot) {
        self.cells.clear();
        self.tool_cells.clear();
        self.tool_images.clear();
        self.image_cache.clear();
        self.expanded_overrides.clear();
        self.active = None;
        self.reveal.clear();
        self.active_compaction_cell = None;
        self.next_cell_id = 0;
        self.follow = true;
        self.top = 0;
        self.unseen_output = false;
        self.viewport.total = 0;
        self.pending_scroll = None;
        self.top_anchor = None;
        self.committed_cell_count = 0;
        self.generation = next_generation();
        for entry in &snapshot.messages {
            self.push_snapshot_message(&entry.message);
        }
        if snapshot.status != loom_app_client::SessionStatus::Running {
            self.finalize_orphaned_snapshot_tools();
        }
        if snapshot.status != loom_app_client::SessionStatus::Running
            && let Some(last_error) = &snapshot.info.last_error
        {
            self.push_cell(error_card::error_cell_from_failure_record(last_error), true);
        }
    }

    fn finalize_orphaned_snapshot_tools(&mut self) {
        for cell in &mut self.cells {
            match &mut cell.kind {
                CellKind::Tool {
                    status,
                    started_at,
                    live_output,
                    ..
                } if *status == ToolStatus::Running => {
                    *status = ToolStatus::Done;
                    *started_at = None;
                    *live_output = None;
                    cell.set_finalized(true);
                }
                CellKind::ActivityGroup { entries, .. } => {
                    let mut group_changed = false;
                    for entry in entries.iter_mut() {
                        if let ActivityEntry::Tool { tool, .. } = entry
                            && tool.status == ToolStatus::Running
                        {
                            tool.status = ToolStatus::Done;
                            tool.started_at = None;
                            tool.live_output = None;
                            group_changed = true;
                        }
                    }
                    if group_changed {
                        activity_group::update_group_state(cell);
                    }
                }
                _ => {}
            }
        }
    }

    /// Globally unique monotonic id assigned to each transcript and refreshed
    /// whenever replaced from a snapshot; inline rendering starts a new
    /// scrollback segment on change.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether any cell is still streaming or running.
    pub fn has_unfinalized_cells(&self) -> bool {
        self.cells.iter().any(|cell| !cell.is_finalized())
    }

    /// Image references extracted from a tool call's result blocks.
    pub fn tool_images(&self, call_id: &str) -> &[ToolImageRef] {
        self.tool_images.get(call_id).map_or(&[], Vec::as_slice)
    }

    /// Access the bounded transcript image decode cache.
    pub fn image_cache(&self) -> &TranscriptImageCache {
        &self.image_cache
    }

    /// Mutably access the bounded transcript image decode cache.
    pub fn image_cache_mut(&mut self) -> &mut TranscriptImageCache {
        &mut self.image_cache
    }

    /// Record image references extracted from tool-result content blocks.
    pub(super) fn record_tool_images(&mut self, call_id: &str, content: &[ContentBlock]) {
        let refs = media::extract_tool_image_refs(content);
        if refs.is_empty() {
            self.tool_images.remove(call_id);
        } else {
            self.tool_images.insert(call_id.to_string(), refs);
        }
    }

    /// Ordered cells currently in the transcript.
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    /// Look up a cell by its stable id.
    pub fn cell(&self, id: CellId) -> Option<&Cell> {
        self.cells.iter().find(|cell| cell.id() == id)
    }

    /// Invalidate cached rendered lines across all cells.
    pub fn invalidate_all(&mut self) {
        for cell in &mut self.cells {
            cell.invalidate();
        }
    }

    pub(super) fn push_cell(&mut self, kind: CellKind, finalized: bool) -> usize {
        let id = CellId::new(self.next_cell_id);
        self.next_cell_id += 1;
        let index = self.cells.len();
        self.cells.push(Cell::new(id, kind, finalized));
        index
    }

    fn push_snapshot_message(&mut self, message: &Message) {
        let has_tool_call = message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolCall { .. }));
        if !has_tool_call
            && let Some(kind) = descriptors::message_cell_kind(message, &self.render_descriptors)
        {
            self.push_cell(kind, true);
            return;
        }
        match message.role {
            Role::System => {}
            Role::User => {
                let kind = user_cell_kind(message, &self.item_renderers);
                self.push_cell(kind, true);
            }
            Role::Assistant => {
                let parts = assistant_parts(&message.content);
                self.push_cell(
                    CellKind::Assistant {
                        parts,
                        markdown_slots: Vec::new(),
                    },
                    true,
                );
                for block in &message.content {
                    if let ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                        ..
                    } = block
                    {
                        let render_text =
                            descriptors::tool_render_text(name, &self.render_descriptors);
                        let hint = activity_group::resolve_group_hint(
                            name,
                            arguments,
                            &self.tool_renderers,
                            &self.render_descriptors,
                        );
                        let tool_data = ToolCellData {
                            call_id: id.clone(),
                            name: name.clone(),
                            arguments: arguments.clone(),
                            output: String::new(),
                            live_output: None,
                            progress: None,
                            status: ToolStatus::Running,
                            is_error: false,
                            error_kind: None,
                            duration_ms: None,
                            started_at: Some(std::time::Instant::now()),
                            truncated: None,
                            structured_output: None,
                            render_text: render_text.clone(),
                        };
                        let index = if let Some(hint) = hint
                            && let Some(group_idx) =
                                activity_group::try_coalesce_tool(self, tool_data, hint)
                        {
                            group_idx
                        } else {
                            self.push_cell(
                                CellKind::Tool {
                                    call_id: id.clone(),
                                    name: name.clone(),
                                    arguments: arguments.clone(),
                                    output: String::new(),
                                    live_output: None,
                                    progress: None,
                                    status: ToolStatus::Running,
                                    is_error: false,
                                    error_kind: None,
                                    duration_ms: None,
                                    started_at: Some(std::time::Instant::now()),
                                    truncated: None,
                                    structured_output: None,
                                    render_text,
                                },
                                false,
                            )
                        };
                        self.tool_cells.insert(id.clone(), index);
                    }
                }
            }
            Role::Tool => {
                for block in &message.content {
                    if let ContentBlock::ToolResult {
                        tool_call_id,
                        tool_name,
                        content,
                        is_error,
                        failure,
                        ..
                    } = block
                    {
                        let error_kind = if *is_error {
                            failure.as_ref().map(|f| f.kind)
                        } else {
                            None
                        };
                        let output = extract_content_output(content);
                        self.record_tool_images(tool_call_id, content);
                        let parsed_truncated = parse_truncation_note(&output);
                        if let Some(&index) = self.tool_cells.get(tool_call_id) {
                            match &mut self.cells[index].kind {
                                CellKind::Tool {
                                    output: cell_output,
                                    status,
                                    is_error: cell_error,
                                    error_kind: cell_error_kind,
                                    started_at,
                                    truncated: cell_truncated,
                                    ..
                                } => {
                                    *cell_output = output;
                                    *status = ToolStatus::Done;
                                    *cell_error = *is_error;
                                    *cell_error_kind = error_kind;
                                    *started_at = None;
                                    *cell_truncated = parsed_truncated;
                                    self.cells[index].invalidate();
                                    self.cells[index].set_finalized(true);
                                }
                                CellKind::ActivityGroup { entries, .. } => {
                                    if let Some((_, tool)) =
                                        activity_group::group_tool_mut(entries, tool_call_id)
                                    {
                                        tool.output = output;
                                        tool.status = ToolStatus::Done;
                                        tool.is_error = *is_error;
                                        tool.error_kind = error_kind;
                                        tool.started_at = None;
                                        tool.truncated = parsed_truncated;
                                    }
                                    activity_group::update_group_state(&mut self.cells[index]);
                                }
                                _ => {}
                            }
                        } else {
                            let name = tool_name.clone().unwrap_or_else(|| "tool".to_string());
                            let render_text =
                                descriptors::tool_render_text(&name, &self.render_descriptors);
                            let index = self.push_cell(
                                CellKind::Tool {
                                    call_id: tool_call_id.clone(),
                                    name,
                                    arguments: Value::Null,
                                    output,
                                    live_output: None,
                                    progress: None,
                                    status: ToolStatus::Done,
                                    is_error: *is_error,
                                    error_kind,
                                    duration_ms: None,
                                    started_at: None,
                                    truncated: parsed_truncated,
                                    structured_output: None,
                                    render_text,
                                },
                                true,
                            );
                            self.tool_cells.insert(tool_call_id.clone(), index);
                        }
                    }
                }
            }
        }
    }

    /// Apply one live session event.
    ///
    /// Returns `true` when the transcript changed. A change while not
    /// following the tail sets the unseen-output marker.
    pub fn apply_event(&mut self, event: &SessionEvent) -> bool {
        let changed = self.apply_event_inner(event);
        if changed && !self.follow {
            self.unseen_output = true;
        }
        changed
    }

    pub(super) fn push_assistant_cell(&mut self) -> usize {
        self.push_cell(
            CellKind::Assistant {
                parts: Vec::new(),
                markdown_slots: Vec::new(),
            },
            false,
        )
    }

    /// Append a notice line to the transcript.
    ///
    /// Marks unseen output when the viewport is scrolled away from the tail,
    /// matching the rule applied to live session events.
    pub fn push_notice(&mut self, text: impl Into<String>, level: NoticeLevel) {
        self.push_cell(
            CellKind::Notice {
                text: text.into(),
                level,
            },
            true,
        );
        if !self.follow {
            self.unseen_output = true;
        }
    }

    /// Append a structured error card to the transcript.
    pub fn push_error_cell(&mut self, kind: CellKind) {
        self.push_cell(kind, true);
        if !self.follow {
            self.unseen_output = true;
        }
    }

    /// Append an error line to the transcript.
    ///
    /// Used for local failures such as RPC errors that do not come from a
    /// session event.
    pub fn push_error(&mut self, message: impl Into<String>) {
        self.push_error_cell(plain_error_cell(message.into()));
    }

    /// Scroll the viewport up by `rows` rows.
    ///
    /// Scrolling up from follow mode leaves follow and moves up from the
    /// bottom; before any render the document height is zero so this keeps the
    /// top at zero while leaving follow mode.
    pub fn scroll_up(&mut self, rows: usize) {
        if rows == 0 {
            return;
        }
        self.pending_scroll = None;
        let max_top = self.viewport.total.saturating_sub(self.viewport.height);
        if self.follow {
            self.follow = false;
            self.top = max_top.saturating_sub(rows);
        } else {
            self.top = self.top.saturating_sub(rows).min(max_top);
        }
    }

    /// Scroll the viewport down by `rows` rows, resuming follow at the bottom.
    pub fn scroll_down(&mut self, rows: usize) {
        if rows == 0 || self.follow {
            return;
        }
        self.pending_scroll = None;
        let max_top = self.viewport.total.saturating_sub(self.viewport.height);
        let next = self.top.saturating_add(rows);
        if next >= max_top {
            self.top = max_top;
            self.follow = true;
            self.unseen_output = false;
        } else {
            self.top = next;
        }
    }

    /// Scroll to the top of the document and leave follow mode.
    pub fn scroll_top(&mut self) {
        self.follow = false;
        self.pending_scroll = None;
        self.top = 0;
    }

    /// Scroll to the bottom, resume follow mode, and clear the unseen marker.
    pub fn scroll_bottom(&mut self) {
        self.follow = true;
        self.pending_scroll = None;
        self.top = self.viewport.total.saturating_sub(self.viewport.height);
        self.unseen_output = false;
    }

    /// Scroll so `cell_id` is visible on the next render, leaving follow mode.
    pub fn scroll_to_cell(&mut self, cell_id: CellId) {
        self.scroll_to_cell_line(cell_id, 0);
    }

    /// Scroll so a cell row is visible on the next render, leaving follow mode.
    ///
    /// `line_index` is a hint within the cell and is clamped to the rendered
    /// row count, so a collapsed tool cell still scrolls to its header row.
    /// The target is centered in the viewport.
    pub fn scroll_to_cell_line(&mut self, cell_id: CellId, line_index: usize) {
        self.follow = false;
        self.pending_scroll = Some(ScrollTarget {
            cell_id,
            hint: ScrollLineHint::Line(line_index),
            center: true,
            before: false,
        });
    }

    /// Scroll so the `ordinal_in_cell`-th rendered occurrence of `query` within
    /// `cell_id` is visible on the next render, leaving follow mode.
    ///
    /// Resolution runs inside rendering after the cell's lines are wrapped and
    /// formatted for the current width, theme, and render options. When the
    /// match is hidden (for example in collapsed tool output) or spans a wrap
    /// boundary, `fallback_line` is used and clamped to the rendered row count.
    pub(crate) fn scroll_to_cell_match(
        &mut self,
        cell_id: CellId,
        query: String,
        case_sensitive: bool,
        ordinal_in_cell: usize,
        fallback_line: usize,
    ) {
        self.follow = false;
        self.pending_scroll = Some(ScrollTarget {
            cell_id,
            hint: ScrollLineHint::SearchMatch {
                query,
                case_sensitive,
                ordinal_in_cell,
                fallback_line,
            },
            center: true,
            before: false,
        });
    }

    /// Whether the viewport is following the tail.
    pub fn is_following(&self) -> bool {
        self.follow
    }

    /// Whether new content arrived while the viewport was scrolled up.
    pub fn has_unseen_output(&self) -> bool {
        self.unseen_output
    }

    /// Top document row of the viewport from the last render or scroll.
    pub fn viewport_offset(&self) -> usize {
        self.top
    }

    /// Restore a scrolled-up viewport offset after a resync transcript rebuild.
    ///
    /// Leaves follow-tail mode disabled so the next render clamps to the new
    /// document bounds instead of jumping back to the tail.
    pub(crate) fn restore_scroll_offset(
        &mut self,
        top: usize,
        width: usize,
        height: usize,
        unseen_output: bool,
    ) {
        self.follow = false;
        self.top = top;
        self.unseen_output = unseen_output;
        self.viewport.width = width;
        self.viewport.height = height;
    }

    /// Total document rows from the last render.
    pub fn viewport_total(&self) -> usize {
        self.viewport.total
    }

    /// Viewport width from the last render.
    pub fn viewport_width(&self) -> usize {
        self.viewport.width
    }

    /// Viewport height from the last render.
    pub fn viewport_height(&self) -> usize {
        self.viewport.height
    }
}

impl Default for Transcript {
    fn default() -> Self {
        Self::new()
    }
}

fn media_placeholder(kind: MediaKind, name: Option<&str>) -> String {
    match kind {
        MediaKind::Image => match name {
            Some(name) if !name.is_empty() => {
                let name = sanitize_text(name).replace('\n', " ");
                format!("[image: {name}]")
            }
            _ => "[image]".to_string(),
        },
        MediaKind::Audio => "[media: audio]".to_string(),
        MediaKind::Video => "[media: video]".to_string(),
        MediaKind::File => "[media: file]".to_string(),
    }
}

pub(super) fn user_cell_kind(
    message: &Message,
    item_renderers: &TranscriptItemRendererRegistry,
) -> CellKind {
    let mut texts = Vec::new();
    let mut attachments = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } => {
                if !text.is_empty() {
                    texts.push(text.as_str());
                }
            }
            ContentBlock::Media { kind, name, .. } => {
                attachments.push(media_placeholder(*kind, name.as_deref()));
            }
            _ => {}
        }
    }
    let joined = texts.join("\n");
    if message.role == Role::User
        && let Some(item) = item_renderers.classify(message)
    {
        return CellKind::CustomItem {
            custom_type: item.custom_type,
            header: item.header,
            meta: item.meta,
            text: item.text,
            child_session_id: item.child_session_id,
        };
    }
    if let Some(summary) = joined.strip_prefix("[compaction summary]\n") {
        return CellKind::CompactionSummary {
            header: None,
            text: summary.to_string(),
            markdown: MarkdownCache::new(),
        };
    }
    if joined == "[compaction summary]" {
        return CellKind::CompactionSummary {
            header: None,
            text: String::new(),
            markdown: MarkdownCache::new(),
        };
    }
    if let Some(summary) = joined.strip_prefix("[branch summary]\n") {
        return CellKind::BranchSummary {
            text: summary.to_string(),
            markdown: MarkdownCache::new(),
        };
    }
    if joined == "[branch summary]" {
        return CellKind::BranchSummary {
            text: String::new(),
            markdown: MarkdownCache::new(),
        };
    }
    CellKind::User {
        text: joined,
        attachments,
    }
}

pub(super) fn assistant_parts(content: &[ContentBlock]) -> Vec<AssistantPart> {
    let mut parts = Vec::new();
    for block in content {
        match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                parts.push(AssistantPart::Text(text.clone()));
            }
            ContentBlock::Thinking { thinking, .. } if !thinking.trim().is_empty() => {
                parts.push(AssistantPart::Thinking(thinking.clone()));
            }
            _ => {}
        }
    }
    parts
}

pub(super) fn extract_content_output(content: &[ContentBlock]) -> String {
    let mut parts = Vec::new();
    for block in content {
        match block {
            ContentBlock::Text { text } => {
                if !text.is_empty() {
                    parts.push(text.clone());
                }
            }
            ContentBlock::Media { kind, name, .. } => {
                parts.push(media_placeholder(*kind, name.as_deref()));
            }
            _ => {}
        }
    }
    parts.join("\n")
}

const TRUNCATION_MARKER: &str = "full output stored as artifact ";

fn is_sha256_hex(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Extracts the artifact reference and original byte length from the
/// output-budget truncation note embedded in persisted tool output.
pub(super) fn parse_truncation_note(text: &str) -> Option<TruncatedOutput> {
    let start = text.find(TRUNCATION_MARKER)? + TRUNCATION_MARKER.len();
    let rest = &text[start..];
    let (id, rest) = rest.split_once(" at ")?;
    let end = rest.rfind(" (")?;
    let _location = &rest[..end];
    let tail = &rest[end + 2..];
    let size_part = tail.split(" bytes)").next()?;
    let total_bytes: usize = size_part.trim().parse().ok()?;
    let id = id.trim();
    if !is_sha256_hex(id) {
        return None;
    }
    Some(TruncatedOutput {
        total_bytes,
        artifact_ref: ArtifactRef {
            id: id.to_string(),
            location: String::new(),
            bytes: total_bytes,
            sha256: None,
        },
    })
}
