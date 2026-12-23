//! Transcript document model for the terminal UI.
//!
//! A [`Transcript`] owns ordered display cells derived from protocol snapshots
//! and live `session/event` notifications, plus streaming state and viewport
//! scroll state. Cells cache their rendered lines per width, theme, and
//! [`RenderOptions`]; the viewport renderer clones only the visible window.

mod cell;
mod descriptors;
mod history;
mod inline;
mod items;
mod render;
mod view;

pub use cell::{AssistantPart, Cell, CellId, CellKind, NoticeLevel, RenderOptions};
pub use items::{TranscriptItem, TranscriptItemRenderer, TranscriptItemRendererRegistry};
pub use view::TranscriptRow;

use std::collections::{BTreeMap, HashMap};

use loom_app_client::{
    CompactionOutcome, CompactionTrigger, ContentBlock, LoomError, MediaKind, Message,
    RetryOutcome, Role, ToolResult,
};
use loom_protocol::ui_descriptors::{UiRenderDescriptor, UiRenderKind};
use loom_protocol::{MessageDelta, SessionEvent, Snapshot, ToolUpdate};
use serde_json::Value;

use crate::markdown::MarkdownCache;
use crate::tool::{ToolRendererRegistry, ToolStatus};
use crate::width::sanitize_text;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartKind {
    Text,
    Thinking,
}

/// Block-index slot mapping a streaming block index to an assistant part.
#[derive(Debug, Clone, Copy)]
enum BlockSlot {
    Empty,
    Part { kind: PartKind, index: usize },
}

#[derive(Debug)]
struct ActiveMessage {
    message_id: String,
    cell_index: usize,
    blocks: Vec<BlockSlot>,
}

/// Metrics captured by the most recent viewport render.
#[derive(Debug, Clone, Copy, Default)]
struct Viewport {
    width: usize,
    height: usize,
    total: usize,
}

/// Requested viewport adjustment resolved on the next render once cell rows
/// are known for the current width and render options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ScrollTarget {
    pub(super) cell_id: CellId,
    pub(super) line_index: usize,
    pub(super) center: bool,
    pub(super) before: bool,
}

/// Ordered transcript cells plus streaming and viewport scroll state.
///
/// The transcript starts in follow-tail mode. Scrolling up leaves follow mode;
/// new content while not following sets the unseen-output marker and keeps the
/// current top offset stable. Rendering only clamps that offset when the
/// document shrinks and never jumps back to the tail on its own.
#[derive(Debug)]
pub struct Transcript {
    cells: Vec<Cell>,
    tool_cells: HashMap<String, usize>,
    active: Option<ActiveMessage>,
    next_cell_id: u64,
    follow: bool,
    top: usize,
    unseen_output: bool,
    viewport: Viewport,
    generation: u64,
    pub(super) pending_scroll: Option<ScrollTarget>,
    top_anchor: Option<(CellId, usize, bool)>,
    render_descriptors: BTreeMap<(String, UiRenderKind, String), UiRenderDescriptor>,
    tool_renderers: ToolRendererRegistry,
    item_renderers: TranscriptItemRendererRegistry,
}

impl Transcript {
    /// Create an empty transcript following the tail.
    pub fn new() -> Self {
        Self {
            cells: Vec::new(),
            tool_cells: HashMap::new(),
            active: None,
            next_cell_id: 0,
            follow: true,
            top: 0,
            unseen_output: false,
            viewport: Viewport::default(),
            generation: 0,
            pending_scroll: None,
            top_anchor: None,
            render_descriptors: BTreeMap::new(),
            tool_renderers: ToolRendererRegistry::new(),
            item_renderers: TranscriptItemRendererRegistry::new(),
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
        self.active = None;
        self.next_cell_id = 0;
        self.follow = true;
        self.top = 0;
        self.unseen_output = false;
        self.viewport.total = 0;
        self.pending_scroll = None;
        self.top_anchor = None;
        self.generation = self.generation.wrapping_add(1);
        for entry in &snapshot.messages {
            self.push_snapshot_message(&entry.message);
        }
    }

    /// Monotonic counter incremented whenever the transcript is replaced from
    /// a snapshot; inline rendering starts a new scrollback segment on change.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether any cell is still streaming or running.
    pub fn has_unfinalized_cells(&self) -> bool {
        self.cells.iter().any(|cell| !cell.is_finalized())
    }

    /// Ordered cells currently in the transcript.
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    /// Look up a cell by its stable id.
    pub fn cell(&self, id: CellId) -> Option<&Cell> {
        self.cells.iter().find(|cell| cell.id() == id)
    }

    fn push_cell(&mut self, kind: CellKind, finalized: bool) -> usize {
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
                        markdown: MarkdownCache::new(),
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
                        let index = self.push_cell(
                            CellKind::Tool {
                                call_id: id.clone(),
                                name: name.clone(),
                                arguments: arguments.clone(),
                                output: String::new(),
                                progress: None,
                                status: ToolStatus::Running,
                                is_error: false,
                                duration_ms: None,
                                truncated: false,
                                structured_output: None,
                                render_text: descriptors::tool_render_text(
                                    name,
                                    &self.render_descriptors,
                                ),
                            },
                            false,
                        );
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
                        ..
                    } = block
                    {
                        let output = extract_content_output(content);
                        if let Some(&index) = self.tool_cells.get(tool_call_id) {
                            if let CellKind::Tool {
                                output: cell_output,
                                status,
                                is_error: cell_error,
                                ..
                            } = &mut self.cells[index].kind
                            {
                                *cell_output = output;
                                *status = ToolStatus::Done;
                                *cell_error = *is_error;
                            }
                            self.cells[index].invalidate();
                            self.cells[index].set_finalized(true);
                        } else {
                            let index = self.push_cell(
                                CellKind::Tool {
                                    call_id: tool_call_id.clone(),
                                    name: tool_name.clone().unwrap_or_else(|| "tool".to_string()),
                                    arguments: Value::Null,
                                    output,
                                    progress: None,
                                    status: ToolStatus::Done,
                                    is_error: *is_error,
                                    duration_ms: None,
                                    truncated: false,
                                    structured_output: None,
                                    render_text: descriptors::tool_render_text(
                                        tool_name.as_deref().unwrap_or("tool"),
                                        &self.render_descriptors,
                                    ),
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

    fn apply_event_inner(&mut self, event: &SessionEvent) -> bool {
        match event {
            SessionEvent::MessageStart {
                message_id, role, ..
            } => {
                if *role != Role::Assistant {
                    return false;
                }
                let cell_index = self.push_assistant_cell();
                self.active = Some(ActiveMessage {
                    message_id: message_id.clone(),
                    cell_index,
                    blocks: Vec::new(),
                });
                true
            }
            SessionEvent::MessageDelta { message_id, delta } => self.apply_delta(message_id, delta),
            SessionEvent::MessageEnd {
                message_id,
                message,
                ..
            } => self.apply_message_end(message_id, message),
            SessionEvent::ToolStart {
                tool_call_id,
                tool_name,
                arguments,
            } => {
                self.apply_tool_start(tool_call_id, tool_name, arguments);
                true
            }
            SessionEvent::ToolUpdate {
                tool_call_id,
                update,
                ..
            } => self.apply_tool_update(tool_call_id, update),
            SessionEvent::ToolEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
                error,
                duration_ms,
                truncated,
            } => {
                self.apply_tool_end(
                    tool_call_id,
                    tool_name,
                    result,
                    *is_error,
                    error.as_ref(),
                    *duration_ms,
                    truncated.is_some(),
                );
                true
            }
            SessionEvent::RetryStart {
                attempt,
                delay_ms,
                reason,
                status_code,
                provider_code,
            } => {
                let text = retry_start_text(
                    *attempt,
                    *delay_ms,
                    &reason.message,
                    *status_code,
                    provider_code.as_deref(),
                );
                self.push_notice(text, NoticeLevel::Warning);
                true
            }
            SessionEvent::RetryEnd { attempt, outcome } => {
                let (level, text) = match outcome {
                    RetryOutcome::Succeeded => {
                        (NoticeLevel::Success, format!("retry {attempt} succeeded"))
                    }
                    RetryOutcome::Cancelled => {
                        (NoticeLevel::Dim, format!("retry {attempt} cancelled"))
                    }
                    RetryOutcome::Exhausted => {
                        (NoticeLevel::Error, format!("retry {attempt} failed"))
                    }
                };
                self.push_notice(text, level);
                true
            }
            SessionEvent::CompactionStart { trigger } => {
                self.push_notice(
                    format!("compacting context ({})", describe_trigger(trigger)),
                    NoticeLevel::Dim,
                );
                true
            }
            SessionEvent::CompactionEnd {
                trigger,
                outcome,
                error,
                ..
            } => {
                let trigger = describe_trigger(trigger);
                let (level, text) = match outcome {
                    CompactionOutcome::Compacted => (
                        NoticeLevel::Success,
                        format!("compaction complete ({trigger})"),
                    ),
                    CompactionOutcome::Skipped => {
                        (NoticeLevel::Dim, format!("compaction skipped ({trigger})"))
                    }
                    CompactionOutcome::Failed => {
                        let reason = error
                            .as_ref()
                            .map_or("unknown error", |error| error.message.as_str());
                        (
                            NoticeLevel::Error,
                            format!("compaction failed ({trigger}): {reason}"),
                        )
                    }
                };
                self.push_notice(text, level);
                true
            }
            SessionEvent::Error { error, .. } => {
                self.push_cell(
                    CellKind::Error {
                        message: error.message.clone(),
                    },
                    true,
                );
                true
            }
            SessionEvent::AgentStart
            | SessionEvent::AgentEnd { .. }
            | SessionEvent::StateChanged { .. }
            | SessionEvent::TurnStart { .. }
            | SessionEvent::TurnEnd { .. }
            | SessionEvent::InteractionPending { .. }
            | SessionEvent::InteractionResolved { .. }
            | SessionEvent::ExtensionState { .. }
            | SessionEvent::UiDescriptors { .. }
            | SessionEvent::UiResources { .. } => false,
            _ => false,
        }
    }

    fn push_assistant_cell(&mut self) -> usize {
        self.push_cell(
            CellKind::Assistant {
                parts: Vec::new(),
                markdown: MarkdownCache::new(),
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

    /// Append an error line to the transcript.
    ///
    /// Used for local failures such as RPC errors that do not come from a
    /// session event.
    pub fn push_error(&mut self, message: impl Into<String>) {
        self.push_cell(
            CellKind::Error {
                message: message.into(),
            },
            true,
        );
        if !self.follow {
            self.unseen_output = true;
        }
    }

    fn ensure_active_cell(&mut self, message_id: &str) -> usize {
        if let Some(active) = self.active.as_ref()
            && active.message_id == message_id
        {
            return active.cell_index;
        }
        let cell_index = self.push_assistant_cell();
        self.active = Some(ActiveMessage {
            message_id: message_id.to_string(),
            cell_index,
            blocks: Vec::new(),
        });
        cell_index
    }

    fn apply_delta(&mut self, message_id: &str, delta: &MessageDelta) -> bool {
        let (index, text, kind) = match delta {
            MessageDelta::TextDelta { index, delta } => (*index, delta.as_str(), PartKind::Text),
            MessageDelta::ThinkingDelta { index, delta } => {
                (*index, delta.as_str(), PartKind::Thinking)
            }
            MessageDelta::ThinkingSignatureDelta { .. }
            | MessageDelta::ToolCallStart { .. }
            | MessageDelta::ToolCallArgsDelta { .. }
            | MessageDelta::BlockEnd { .. } => return false,
            _ => return false,
        };
        if text.is_empty() {
            return false;
        }
        let cell_index = self.ensure_active_cell(message_id);
        let active = self
            .active
            .as_mut()
            .expect("active message set by ensure_active_cell");
        while active.blocks.len() <= index {
            active.blocks.push(BlockSlot::Empty);
        }
        let slot = &mut active.blocks[index];
        let parts = match &mut self.cells[cell_index].kind {
            CellKind::Assistant { parts, .. } => parts,
            _ => return false,
        };
        match *slot {
            BlockSlot::Empty => {
                let part_index = parts.len();
                parts.push(match kind {
                    PartKind::Text => AssistantPart::Text(text.to_string()),
                    PartKind::Thinking => AssistantPart::Thinking(text.to_string()),
                });
                *slot = BlockSlot::Part {
                    kind,
                    index: part_index,
                };
            }
            BlockSlot::Part {
                kind: existing_kind,
                index: part_index,
            } => {
                if existing_kind == kind {
                    match &mut parts[part_index] {
                        AssistantPart::Text(existing) => existing.push_str(text),
                        AssistantPart::Thinking(existing) => existing.push_str(text),
                    }
                } else {
                    parts[part_index] = match kind {
                        PartKind::Text => AssistantPart::Text(text.to_string()),
                        PartKind::Thinking => AssistantPart::Thinking(text.to_string()),
                    };
                    *slot = BlockSlot::Part {
                        kind,
                        index: part_index,
                    };
                }
            }
        }
        self.cells[cell_index].invalidate();
        true
    }

    fn apply_message_end(&mut self, message_id: &str, message: &Message) -> bool {
        if !matches!(message.role, Role::System)
            && let Some(kind) = descriptors::message_cell_kind(message, &self.render_descriptors)
        {
            let reuse = self
                .active
                .as_ref()
                .filter(|active| active.message_id == message_id)
                .map(|active| active.cell_index);
            if let Some(index) = reuse {
                self.cells[index].kind = kind;
                self.cells[index].invalidate();
                self.cells[index].set_finalized(true);
            } else {
                self.push_cell(kind, true);
            }
            self.active = None;
            return true;
        }
        match message.role {
            Role::User => {
                self.push_cell(user_cell_kind(message, &self.item_renderers), true);
                true
            }
            Role::Assistant => {
                let parts = assistant_parts(&message.content);
                let reuse = self
                    .active
                    .as_ref()
                    .filter(|active| active.message_id == message_id)
                    .map(|active| active.cell_index);
                if let Some(index) = reuse {
                    if let CellKind::Assistant {
                        parts: cell_parts, ..
                    } = &mut self.cells[index].kind
                    {
                        *cell_parts = parts;
                    }
                    self.cells[index].invalidate();
                    self.cells[index].set_finalized(true);
                } else {
                    self.push_cell(
                        CellKind::Assistant {
                            parts,
                            markdown: MarkdownCache::new(),
                        },
                        true,
                    );
                }
                self.active = None;
                true
            }
            Role::Tool | Role::System => false,
        }
    }

    fn apply_tool_start(&mut self, tool_call_id: &str, tool_name: &str, arguments: &Value) {
        if let Some(&index) = self.tool_cells.get(tool_call_id) {
            if let CellKind::Tool {
                name,
                arguments: cell_arguments,
                output,
                progress,
                status,
                is_error,
                duration_ms,
                truncated,
                structured_output,
                render_text,
                ..
            } = &mut self.cells[index].kind
            {
                *name = tool_name.to_string();
                *cell_arguments = arguments.clone();
                output.clear();
                *progress = None;
                *status = ToolStatus::Running;
                *is_error = false;
                *duration_ms = None;
                *truncated = false;
                *structured_output = None;
                *render_text = descriptors::tool_render_text(tool_name, &self.render_descriptors);
            }
            self.cells[index].invalidate();
            self.cells[index].set_finalized(false);
        } else {
            let index = self.push_cell(
                CellKind::Tool {
                    call_id: tool_call_id.to_string(),
                    name: tool_name.to_string(),
                    arguments: arguments.clone(),
                    output: String::new(),
                    progress: None,
                    status: ToolStatus::Running,
                    is_error: false,
                    duration_ms: None,
                    truncated: false,
                    structured_output: None,
                    render_text: descriptors::tool_render_text(tool_name, &self.render_descriptors),
                },
                false,
            );
            self.tool_cells.insert(tool_call_id.to_string(), index);
        }
    }

    fn apply_tool_update(&mut self, tool_call_id: &str, update: &ToolUpdate) -> bool {
        let Some(&index) = self.tool_cells.get(tool_call_id) else {
            return false;
        };
        // Progress after a terminal result would unfinalize a committed cell.
        if matches!(update, ToolUpdate::Progress { .. })
            && let CellKind::Tool {
                status: ToolStatus::Done,
                ..
            } = &self.cells[index].kind
        {
            return false;
        }
        match update {
            ToolUpdate::StdoutDelta { delta } | ToolUpdate::StderrDelta { delta } => {
                if delta.is_empty() {
                    return false;
                }
                if let CellKind::Tool { output, .. } = &mut self.cells[index].kind {
                    output.push_str(delta);
                } else {
                    return false;
                }
            }
            ToolUpdate::Progress { data } => {
                // Keep only the latest progress payload so repeated updates
                // replace the line instead of growing the cell unboundedly.
                let next = progress_text(data);
                if let CellKind::Tool { progress, .. } = &mut self.cells[index].kind {
                    *progress = next;
                } else {
                    return false;
                }
            }
            _ => return false,
        }
        self.cells[index].invalidate();
        self.cells[index].set_finalized(false);
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_tool_end(
        &mut self,
        tool_call_id: &str,
        tool_name: &str,
        result: &ToolResult,
        is_error: bool,
        error: Option<&LoomError>,
        duration_ms: Option<u64>,
        truncated: bool,
    ) {
        let extracted = extract_content_output(&result.content);
        let output = if extracted.is_empty() {
            if let Some(message) = error
                .map(|error| error.message.as_str())
                .or_else(|| result.error.as_ref().map(|error| error.message.as_str()))
            {
                message.to_string()
            } else {
                extracted
            }
        } else {
            extracted
        };
        let is_error = is_error || result.is_error;
        if let Some(&index) = self.tool_cells.get(tool_call_id) {
            if let CellKind::Tool {
                output: cell_output,
                progress: cell_progress,
                status,
                is_error: cell_error,
                duration_ms: cell_duration,
                truncated: cell_truncated,
                structured_output: cell_structured_output,
                ..
            } = &mut self.cells[index].kind
            {
                *cell_output = output;
                *cell_progress = None;
                *status = ToolStatus::Done;
                *cell_error = is_error;
                *cell_duration = duration_ms;
                *cell_truncated = truncated;
                *cell_structured_output = result.structured_output.clone();
            }
            self.cells[index].invalidate();
            self.cells[index].set_finalized(true);
        } else {
            let index = self.push_cell(
                CellKind::Tool {
                    call_id: tool_call_id.to_string(),
                    name: tool_name.to_string(),
                    arguments: Value::Null,
                    output,
                    progress: None,
                    status: ToolStatus::Done,
                    is_error,
                    duration_ms,
                    truncated,
                    structured_output: result.structured_output.clone(),
                    render_text: descriptors::tool_render_text(tool_name, &self.render_descriptors),
                },
                true,
            );
            self.tool_cells.insert(tool_call_id.to_string(), index);
        }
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
        self.top = 0;
    }

    /// Scroll to the bottom, resume follow mode, and clear the unseen marker.
    pub fn scroll_bottom(&mut self) {
        self.follow = true;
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
            line_index,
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

fn user_cell_kind(message: &Message, item_renderers: &TranscriptItemRendererRegistry) -> CellKind {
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
            text: summary.to_string(),
            markdown: MarkdownCache::new(),
        };
    }
    if joined == "[compaction summary]" {
        return CellKind::CompactionSummary {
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

fn assistant_parts(content: &[ContentBlock]) -> Vec<AssistantPart> {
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

fn extract_content_output(content: &[ContentBlock]) -> String {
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

/// Flatten a tool progress payload into display text.
///
/// String payloads render directly; structured payloads render as compact
/// JSON so arbitrary values never panic or explode into many lines.
fn progress_text(data: &Value) -> Option<String> {
    let text = match data {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

fn retry_start_text(
    attempt: u32,
    delay_ms: u64,
    message: &str,
    status_code: Option<u16>,
    provider_code: Option<&str>,
) -> String {
    let mut text = format!("retry {attempt} in {delay_ms} ms: {message}");
    let mut details = Vec::new();
    if let Some(code) = status_code {
        details.push(format!("status {code}"));
    }
    if let Some(code) = provider_code
        && !code.is_empty()
    {
        details.push(code.to_string());
    }
    if !details.is_empty() {
        text.push_str(&format!(" ({})", details.join(", ")));
    }
    text
}

fn describe_trigger(trigger: &CompactionTrigger) -> String {
    match trigger {
        CompactionTrigger::Threshold { estimated_tokens } => {
            format!("auto threshold: {estimated_tokens} tokens")
        }
        CompactionTrigger::Overflow { attempt } => format!("overflow attempt {attempt}"),
        CompactionTrigger::Manual => "manual".to_string(),
    }
}
