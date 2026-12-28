//! Host-supplied classification of custom transcript items.
//!
//! The frontend renders every user-role message as ordinary conversation unless
//! a host registers a [`TranscriptItemRenderer`] that recognizes it and returns
//! a generic [`TranscriptItem`]. Domain framing (for example extension or
//! subagent notifications) stays in the host crate.

use std::fmt;
use std::sync::Arc;

use loom_app_client::Message;

use super::Transcript;

/// Descriptor for one host-classified custom transcript item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptItem {
    /// Generic custom item type identifier.
    pub custom_type: String,
    /// Header line rendered above the item body.
    pub header: String,
    /// Optional metadata lines rendered dim below the header.
    pub meta: Vec<String>,
    /// Item body text.
    pub text: String,
    /// Optional related child session id for the read-only side panel.
    pub child_session_id: Option<String>,
}

/// Host hook classifying protocol messages into custom transcript items.
pub trait TranscriptItemRenderer: Send + Sync {
    /// Return a custom item when `message` is not ordinary conversation text.
    fn classify(&self, message: &Message) -> Option<TranscriptItem>;
}

/// Ordered registry of host transcript item renderers.
#[derive(Clone, Default)]
pub struct TranscriptItemRendererRegistry {
    renderers: Vec<Arc<dyn TranscriptItemRenderer>>,
}

impl fmt::Debug for TranscriptItemRendererRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TranscriptItemRendererRegistry")
            .field("renderers", &self.renderers.len())
            .finish()
    }
}

impl PartialEq for TranscriptItemRendererRegistry {
    fn eq(&self, other: &Self) -> bool {
        self.renderers.len() == other.renderers.len()
            && self
                .renderers
                .iter()
                .zip(&other.renderers)
                .all(|(left, right)| Arc::ptr_eq(left, right))
    }
}

impl Eq for TranscriptItemRendererRegistry {}

impl TranscriptItemRendererRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a renderer; earlier renderers are consulted first.
    pub fn register(&mut self, renderer: Arc<dyn TranscriptItemRenderer>) {
        self.renderers.push(renderer);
    }

    /// Builder form of [`Self::register`].
    pub fn with_renderer(mut self, renderer: Arc<dyn TranscriptItemRenderer>) -> Self {
        self.register(renderer);
        self
    }

    /// Classify `message` using the first matching renderer.
    pub fn classify(&self, message: &Message) -> Option<TranscriptItem> {
        self.renderers
            .iter()
            .find_map(|renderer| renderer.classify(message))
    }
}

/// Latest child session id referenced by a custom item or a host tool renderer.
pub(super) fn latest_child_session_id(transcript: &Transcript) -> Option<String> {
    for cell in transcript.cells().iter().rev() {
        match cell.kind() {
            super::CellKind::CustomItem {
                child_session_id, ..
            } => {
                if let Some(id) = child_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    return Some(id.to_string());
                }
            }
            super::CellKind::Tool { name, output, .. } => {
                if let Some(id) = transcript.tool_renderers().child_session_id(name, output) {
                    return Some(id);
                }
            }
            super::CellKind::ActivityGroup { entries, .. } => {
                for entry in entries.iter().rev() {
                    if let super::ActivityEntry::Tool { tool, .. } = entry
                        && let Some(id) = transcript
                            .tool_renderers()
                            .child_session_id(&tool.name, &tool.output)
                    {
                        return Some(id);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

impl Transcript {
    /// Reconstruct a transcript from a page of snapshot messages.
    ///
    /// Used by the read-only side panel, which receives `session/history`
    /// pages instead of a full session snapshot.
    pub fn from_snapshot_messages(messages: &[loom_app_client::SnapshotMessage]) -> Self {
        Self::from_snapshot_messages_with_item_renderers(
            messages,
            TranscriptItemRendererRegistry::new(),
        )
    }

    /// Reconstruct a transcript from a page of snapshot messages using host
    /// item renderers for classification.
    pub fn from_snapshot_messages_with_item_renderers(
        messages: &[loom_app_client::SnapshotMessage],
        item_renderers: TranscriptItemRendererRegistry,
    ) -> Self {
        let mut transcript = Self::new();
        transcript.item_renderers = item_renderers;
        for entry in messages {
            transcript.push_snapshot_message(&entry.message);
        }
        transcript
    }

    /// Most recent child session id referenced in this transcript.
    ///
    /// Custom item cells contribute their `child_session_id`; tool cells query
    /// the renderer registered for their tool name. Returns `None` when no
    /// reference appears.
    pub fn latest_child_session_id(&self) -> Option<String> {
        latest_child_session_id(self)
    }
}
