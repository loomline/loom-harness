//! Transcript cell types and per-cell rendered-line caches.

use std::time::Instant;

use loom_app_client::{ErrorKind, SubsessionDescriptor};
use loom_protocol::TruncatedOutput;
use loom_protocol::ui_descriptors::{UiRenderKind, UiRenderSlots};
use ratatui::text::Line;
use serde_json::Value;

use crate::diff::{DiffLayout, LineChrome, detect_diff_chrome};
use crate::markdown::{MarkdownCache, MarkdownTransformPipeline};
use crate::theme::Theme;
use crate::tool::{ToolRendererRegistry, ToolStatus};

/// Data carried by a single tool invocation inside a cell or activity group.
#[derive(Debug, Clone)]
pub struct ToolCellData {
    /// Protocol call id used to match updates and results.
    pub call_id: String,
    /// Tool name as reported by the model.
    pub name: String,
    /// Raw JSON arguments, or `null` when no start event was seen.
    pub arguments: Value,
    /// Accumulated or final output text.
    pub output: String,
    /// Latest transient progress payload, cleared when the call ends.
    pub progress: Option<String>,
    /// Running or finished status.
    pub status: ToolStatus,
    /// Whether the tool call failed.
    pub is_error: bool,
    /// Structured error classification when the tool call failed.
    pub error_kind: Option<ErrorKind>,
    /// Wall-clock duration when known.
    pub duration_ms: Option<u64>,
    /// Local start timestamp while running (used for elapsed timer display).
    pub started_at: Option<Instant>,
    /// Truncation metadata and artifact reference when upstream output was truncated.
    pub truncated: Option<TruncatedOutput>,
    /// Optional machine-readable output payload attached by the tool.
    pub structured_output: Option<Value>,
    /// Plain-text fallback supplied by a matching tool render descriptor.
    pub render_text: Option<String>,
}

/// One entry inside a coalesced [`CellKind::ActivityGroup`].
#[derive(Debug, Clone)]
pub enum ActivityEntry {
    /// A tool invocation belonging to this group.
    Tool {
        /// Compact one-line summary shown in the collapsed group tree.
        item_summary: String,
        /// Full tool call state.
        tool: Box<ToolCellData>,
    },
    /// Collapsed thinking text absorbed between consecutive grouped tool calls.
    AbsorbedThinking(String),
}

/// One ordered piece of an assistant message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistantPart {
    /// Assistant-visible Markdown text.
    Text(String),
    /// Model thinking text, shown only when `thinking_visible` is enabled.
    Thinking(String),
}

/// Severity level of a transcript notice line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    /// Informational lifecycle line.
    Dim,
    /// Retry or warning line.
    Warning,
    /// Successful lifecycle line.
    Success,
    /// Failed lifecycle line.
    Error,
}

/// Visible content of one transcript cell.
#[derive(Debug)]
pub enum CellKind {
    /// User prompt text with media placeholders rendered beneath it.
    User {
        /// Prompt text blocks joined with newlines.
        text: String,
        /// Media placeholder labels such as `[image: name]`.
        attachments: Vec<String>,
    },
    /// Assistant response made of ordered text and thinking parts.
    Assistant {
        /// Ordered text and thinking parts.
        parts: Vec<AssistantPart>,
        /// Persistent Markdown cache for streaming text parts.
        markdown: MarkdownCache,
    },
    /// One tool invocation and its streamed or final output.
    Tool {
        /// Protocol call id used to match updates and results.
        call_id: String,
        /// Tool name as reported by the model.
        name: String,
        /// Raw JSON arguments, or `null` when no start event was seen.
        arguments: Value,
        /// Accumulated or final output text.
        output: String,
        /// Latest transient progress payload, cleared when the call ends.
        progress: Option<String>,
        /// Running or finished status.
        status: ToolStatus,
        /// Whether the tool call failed.
        is_error: bool,
        /// Structured error classification when the tool call failed.
        error_kind: Option<ErrorKind>,
        /// Wall-clock duration when known.
        duration_ms: Option<u64>,
        /// Local start timestamp while running (used for elapsed timer display).
        started_at: Option<Instant>,
        /// Truncation metadata and artifact reference when upstream output was truncated.
        truncated: Option<TruncatedOutput>,
        /// Optional machine-readable output payload attached by the tool.
        structured_output: Option<Value>,
        /// Plain-text fallback supplied by a matching tool render descriptor.
        render_text: Option<String>,
    },
    /// Coalesced sequence of related tool calls and optional absorbed thinking.
    ActivityGroup {
        /// Coalescing key shared by entries in this group.
        group_key: String,
        /// Header label shown while any entry is running.
        active_label: String,
        /// Header label shown once all entries have finished.
        done_label: String,
        /// Ordered entries belonging to this group.
        entries: Vec<ActivityEntry>,
        /// Earliest local start timestamp among running entries.
        started_at: Option<Instant>,
    },
    /// Extension message or entry rendered through a declarative render
    /// descriptor, with the plain-text fallback always shown.
    Rendered {
        /// Extension that owns the render descriptor.
        extension: String,
        /// Descriptor kind used for the lookup key.
        kind: UiRenderKind,
        /// Extension-defined custom type.
        custom_type: String,
        /// Optional descriptor title.
        title: Option<String>,
        /// Optional descriptor label.
        label: Option<String>,
        /// Optional descriptor accent token.
        accent: Option<String>,
        /// Plain-text fallback body.
        text: String,
        /// Optional structured JSON content for fallback/detail rendering.
        structured_content: Option<Value>,
        /// Optional per-slot text overrides.
        slots: Option<UiRenderSlots>,
    },
    /// Compaction summary message rendered under a dim header.
    CompactionSummary {
        /// Optional timeline header override (for example with token counts).
        header: Option<String>,
        /// Summary Markdown extracted after the protocol prefix.
        text: String,
        /// Markdown cache for the summary body.
        markdown: MarkdownCache,
    },
    /// Branch summary message rendered under a dim header.
    BranchSummary {
        /// Summary Markdown extracted after the protocol prefix.
        text: String,
        /// Markdown cache for the summary body.
        markdown: MarkdownCache,
    },
    /// Host-classified custom transcript item rendered with a header,
    /// optional metadata lines, and a body instead of a user prompt bubble.
    CustomItem {
        /// Host-defined custom item type identifier.
        custom_type: String,
        /// Header line rendered dim above the item.
        header: String,
        /// Optional metadata lines rendered dim under the header.
        meta: Vec<String>,
        /// Item body text.
        text: String,
        /// Optional related child session id for the side panel.
        child_session_id: Option<String>,
    },
    /// Live-updating subsession status card rendered from
    /// `SessionEvent::SubsessionUpdated`.
    SubsessionCard {
        /// Latest descriptor emitted for this child session.
        descriptor: SubsessionDescriptor,
    },
    /// Lifecycle or warning notice line.
    Notice {
        /// Notice text.
        text: String,
        /// Visual severity level.
        level: NoticeLevel,
    },
    /// Session-level error card.
    Error {
        /// Error message text.
        message: String,
        /// Structured error classification when reported.
        kind: Option<ErrorKind>,
        /// Optional HTTP status code from upstream/provider details.
        http_status: Option<u16>,
        /// Optional provider-specific error code.
        provider_code: Option<String>,
        /// Optional request id for tracing/support.
        request_id: Option<String>,
        /// Whether the failure is retryable.
        retryable: bool,
        /// Optional domain-agnostic remediation hint.
        remediation: Option<String>,
    },
}

/// How transcript cells are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenderOptions {
    /// Whether tool output is shown expanded instead of collapsed.
    pub tools_expanded: bool,
    /// Whether assistant thinking parts are visible.
    pub thinking_visible: bool,
    /// Preferred layout for diff-rendering tool outputs.
    pub diff_layout: DiffLayout,
}

/// Stable identity of one transcript cell.
///
/// Ids are assigned monotonically as cells are created and stay attached to the
/// cell through streaming updates and finalization. Snapshot replacement clears
/// all cells and restarts ids from zero so reconstructed transcripts are
/// deterministic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CellId(u64);

impl CellId {
    pub(crate) const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Numeric id value, unique among cells since the last snapshot replacement.
    pub const fn value(self) -> u64 {
        self.0
    }
}

/// Cached rendered lines for one cell under a specific render configuration.
#[derive(Debug)]
struct CachedLines {
    width: usize,
    theme: Theme,
    options: RenderOptions,
    lines: Vec<Line<'static>>,
    chrome: Option<Vec<Option<LineChrome>>>,
}

/// Fast heuristic row-count estimate used for uncached offscreen cells.
fn estimate_cell_height(kind: &CellKind) -> usize {
    match kind {
        CellKind::User { text, attachments } => {
            let text_rows = if text.trim().is_empty() {
                0
            } else {
                text.lines().count().max(1)
            };
            text_rows + attachments.len()
        }
        CellKind::Assistant { parts, .. } => {
            let mut total = 0usize;
            let mut chunks = 0usize;
            for part in parts {
                match part {
                    AssistantPart::Text(text) if !text.trim().is_empty() => {
                        total += text.lines().count().max(1);
                        chunks += 1;
                    }
                    AssistantPart::Thinking(text) if !text.trim().is_empty() => {
                        total += 1;
                        chunks += 1;
                    }
                    _ => {}
                }
            }
            total + chunks.saturating_sub(1)
        }
        CellKind::Tool { output, .. } => {
            let body_rows = if output.is_empty() {
                0
            } else {
                output.lines().count().clamp(1, 6)
            };
            1 + body_rows
        }
        CellKind::ActivityGroup { entries, .. } => 1 + entries.len().min(4),
        CellKind::CompactionSummary { text, .. } | CellKind::BranchSummary { text, .. } => {
            usize::from(!text.trim().is_empty())
        }
        CellKind::CustomItem { meta, text, .. } => 1 + meta.len() + text.lines().count().min(6),
        CellKind::SubsessionCard { descriptor } => {
            1 + usize::from(!descriptor.description.trim().is_empty())
        }
        CellKind::Rendered { text, .. } => text.lines().count().clamp(1, 6),
        CellKind::Notice { text, .. } => {
            if text.trim().is_empty() {
                0
            } else {
                text.lines().count().max(1)
            }
        }
        CellKind::Error {
            message,
            kind,
            remediation,
            ..
        } => {
            message.lines().count().max(1)
                + usize::from(kind.is_some())
                + usize::from(remediation.is_some())
        }
    }
}

/// One transcript entry with a cached rendering of its content.
///
/// The cached lines are invalidated whenever the cell mutates or when width,
/// theme, or options change. A per-cell render counter is exposed for cache
/// tests. Each cell carries a stable [`CellId`] and a finalization flag used by
/// future selection, search, and inline commit boundaries; neither changes the
/// rendered content or revision.
#[derive(Debug)]
pub struct Cell {
    pub(crate) kind: CellKind,
    id: CellId,
    finalized: bool,
    cache: Option<CachedLines>,
    last_known_height: usize,
    revision: u64,
    render_count: u64,
}

impl Cell {
    pub(crate) fn new(id: CellId, kind: CellKind, finalized: bool) -> Self {
        let last_known_height = estimate_cell_height(&kind);
        Self {
            kind,
            id,
            finalized,
            cache: None,
            last_known_height,
            revision: 0,
            render_count: 0,
        }
    }

    /// Stable identity of this cell within its transcript.
    pub fn id(&self) -> CellId {
        self.id
    }

    /// Whether this cell's content is complete and no longer streaming.
    ///
    /// Streaming assistant and running tool cells stay live until their
    /// `message_end`/`tool_end`; snapshot cells are final except tools that are
    /// still running. Notices and error lines are final immediately.
    pub fn is_finalized(&self) -> bool {
        self.finalized
    }

    /// Visible content of this cell.
    pub fn kind(&self) -> &CellKind {
        &self.kind
    }

    /// Mutation revision; bumped every time the cached lines are invalidated.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Number of times this cell's content has been rendered from scratch.
    pub fn render_count(&self) -> u64 {
        self.render_count
    }

    /// Whether this cell currently retains cached rendered lines.
    pub fn is_cached(&self) -> bool {
        self.cache.is_some()
    }

    /// Last rendered (or estimated) row height for this cell.
    pub fn last_known_height(&self) -> usize {
        self.last_known_height
    }

    pub(crate) fn set_finalized(&mut self, finalized: bool) {
        self.finalized = finalized;
    }

    pub(crate) fn set_id(&mut self, id: CellId) {
        self.id = id;
    }

    pub(crate) fn invalidate(&mut self) {
        self.cache = None;
        self.revision = self.revision.wrapping_add(1);
    }

    pub(crate) fn evict_cache(&mut self) {
        self.cache = None;
    }

    pub(crate) fn has_cache(&self) -> bool {
        self.cache.is_some()
    }

    pub(crate) fn is_cached_for(
        &self,
        width: usize,
        theme: &Theme,
        options: RenderOptions,
    ) -> bool {
        self.cache.as_ref().is_some_and(|cached| {
            cached.width == width && cached.theme == *theme && cached.options == options
        })
    }

    pub(crate) fn display_height(&self) -> usize {
        self.cache
            .as_ref()
            .map_or(self.last_known_height, |cached| cached.lines.len())
    }

    pub(crate) fn cached_chrome(&self) -> Option<&[Option<LineChrome>]> {
        self.cache.as_ref()?.chrome.as_deref()
    }

    pub(crate) fn is_running_tool(&self) -> bool {
        match &self.kind {
            CellKind::Tool { status, .. } => *status == ToolStatus::Running,
            CellKind::ActivityGroup { entries, .. } => entries.iter().any(|entry| {
                matches!(
                    entry,
                    ActivityEntry::Tool { tool, .. } if tool.status == ToolStatus::Running
                )
            }),
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ensure_lines(
        &mut self,
        width: usize,
        theme: &Theme,
        options: RenderOptions,
        spinner_tick: u64,
        renderers: &ToolRendererRegistry,
        descriptors: &super::descriptors::RenderDescriptorMap,
        markdown_transforms: &MarkdownTransformPipeline,
    ) {
        let fresh = self.cache.as_ref().is_some_and(|cached| {
            cached.width == width && cached.theme == *theme && cached.options == options
        });
        if fresh {
            return;
        }
        let lines = super::render::render_cell(
            &mut self.kind,
            self.finalized,
            width,
            theme,
            options,
            spinner_tick,
            renderers,
            descriptors,
            markdown_transforms,
        );
        let chrome = if matches!(
            &self.kind,
            CellKind::Tool { .. } | CellKind::ActivityGroup { .. }
        ) {
            detect_diff_chrome(&lines, theme)
        } else {
            None
        };
        self.last_known_height = lines.len();
        self.cache = Some(CachedLines {
            width,
            theme: *theme,
            options,
            lines,
            chrome,
        });
        self.render_count += 1;
    }

    pub(crate) fn cached_lines(&self) -> &[Line<'static>] {
        self.cache
            .as_ref()
            .map_or(&[], |cached| cached.lines.as_slice())
    }
}
