//! Bounded head + tail output buffer with incremental cursor reads and
//! `BlobStore` spill support.

use loom_artifacts::BlobStore;
use loom_core::ArtifactRef;
use serde::{Deserialize, Serialize};

/// Default per-task output buffer cap (64 KiB).
pub const DEFAULT_OUTPUT_BUFFER_BYTES: usize = 64 * 1024;

/// Default inline character budget for persisted task notifications.
pub const DEFAULT_NOTIFICATION_MAX_CHARS: usize = 6_000;

/// Monotonic byte offset cursor into a task's output stream.
pub type OutputCursor = u64;

/// Incremental slice returned by [`TaskOutputBuffer::read_from`] or
/// [`crate::TaskRegistry::read_output`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskOutputRead {
    pub task_id: String,
    pub state: crate::TaskState,
    pub is_terminal: bool,
    pub output: String,
    pub next_cursor: OutputCursor,
    pub total_bytes: u64,
    pub omitted_bytes: u64,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_ref: Option<ArtifactRef>,
}

/// Bounded head + tail byte storage supporting incremental cursor reads.
///
/// The first `head_cap` bytes and the most recent `tail_cap` bytes are kept.
/// Any bytes written between them are dropped and tracked in `omitted_bytes`
/// so callers never silently lose track of truncation.
pub struct TaskOutputBuffer {
    head_cap: usize,
    tail_cap: usize,
    head: Vec<u8>,
    tail: Vec<u8>,
    total_bytes: u64,
}

impl TaskOutputBuffer {
    pub fn new(max_bytes: usize) -> Self {
        let cap = max_bytes.max(1);
        let head_cap = cap / 2;
        let tail_cap = cap - head_cap;
        Self {
            head_cap,
            tail_cap,
            head: Vec::new(),
            tail: Vec::new(),
            total_bytes: 0,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut rest = bytes;
        if self.head.len() < self.head_cap {
            let take = (self.head_cap - self.head.len()).min(rest.len());
            self.head.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
        }
        if !rest.is_empty() && self.tail_cap > 0 {
            if rest.len() >= self.tail_cap {
                self.tail.clear();
                self.tail
                    .extend_from_slice(&rest[rest.len() - self.tail_cap..]);
            } else {
                let overflow = (self.tail.len() + rest.len()).saturating_sub(self.tail_cap);
                if overflow > 0 {
                    self.tail.drain(..overflow);
                }
                self.tail.extend_from_slice(rest);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes.len() as u64);
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn omitted_bytes(&self) -> u64 {
        let retained = (self.head.len() + self.tail.len()) as u64;
        self.total_bytes.saturating_sub(retained)
    }

    pub fn is_truncated(&self) -> bool {
        self.omitted_bytes() > 0
    }

    fn tail_start_offset(&self) -> u64 {
        self.total_bytes.saturating_sub(self.tail.len() as u64)
    }

    /// Read bytes starting at `cursor`, returning at most `max_bytes` bytes
    /// (decoded lossily as UTF-8), the advanced cursor, omitted bytes in the
    /// skipped gap (if any), and whether truncation occurred.
    pub fn read_from(
        &self,
        cursor: OutputCursor,
        max_bytes: Option<usize>,
    ) -> (String, OutputCursor, u64, bool) {
        let total = self.total_bytes;
        let head_end = self.head.len() as u64;
        let tail_start = self.tail_start_offset();
        let limit = max_bytes.unwrap_or(self.head_cap + self.tail_cap);

        if cursor >= total || limit == 0 {
            return (String::new(), cursor.min(total), 0, self.is_truncated());
        }

        let mut out = Vec::new();
        let mut omitted = 0u64;
        let mut truncated = self.is_truncated();
        let mut next_cursor = cursor;

        if cursor < head_end {
            let start = cursor as usize;
            let avail = self.head.len() - start;
            let take = avail.min(limit);
            out.extend_from_slice(&self.head[start..start + take]);
            next_cursor = cursor + take as u64;
            if next_cursor == head_end && out.len() < limit && tail_start > head_end {
                omitted = omitted.saturating_add(tail_start - head_end);
                truncated = true;
                next_cursor = tail_start;
            }
        } else if cursor < tail_start {
            omitted = omitted.saturating_add(tail_start - cursor);
            truncated = true;
            next_cursor = tail_start;
        }

        if next_cursor >= tail_start && out.len() < limit && next_cursor < total {
            let start = (next_cursor - tail_start) as usize;
            let avail = self.tail.len() - start;
            let take = avail.min(limit - out.len());
            out.extend_from_slice(&self.tail[start..start + take]);
            next_cursor += take as u64;
        }

        let text = String::from_utf8_lossy(&out).into_owned();
        (text, next_cursor, omitted, truncated)
    }

    /// Snapshot of currently retained bytes (head + marker if omitted + tail).
    pub fn snapshot_text(&self) -> String {
        let head_text = String::from_utf8_lossy(&self.head);
        let tail_text = String::from_utf8_lossy(&self.tail);
        let omitted = self.omitted_bytes();
        if omitted == 0 {
            format!("{head_text}{tail_text}")
        } else {
            format!("{head_text}\n... [{omitted} bytes omitted] ...\n{tail_text}")
        }
    }

    /// Snapshot of currently retained raw bytes for optional spill storage.
    pub fn snapshot_bytes(&self) -> Vec<u8> {
        let omitted = self.omitted_bytes();
        if omitted == 0 {
            let mut buf = Vec::with_capacity(self.head.len() + self.tail.len());
            buf.extend_from_slice(&self.head);
            buf.extend_from_slice(&self.tail);
            buf
        } else {
            self.snapshot_text().into_bytes()
        }
    }
}

/// Tail-truncate `text` to at most `max_chars` characters, preserving a short
/// receipt when truncated or spilled to a [`BlobStore`].
pub fn truncate_notification_text(
    text: &str,
    max_chars: usize,
    artifact_ref: Option<&ArtifactRef>,
) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    let header = match artifact_ref {
        Some(art) => format!(
            "[output truncated ({char_count} chars); full output: {}]\n",
            art.location
        ),
        None => format!("[output truncated ({char_count} chars)]\n"),
    };
    let header_chars = header.chars().count();
    if header_chars >= max_chars {
        return header.chars().take(max_chars).collect();
    }
    let tail_budget = max_chars - header_chars;
    let skip = char_count - tail_budget;
    let tail = match text.char_indices().nth(skip) {
        Some((idx, _)) => &text[idx..],
        None => "",
    };
    format!("{header}{tail}")
}

/// Spill `full_text` to `blob_store` when it exceeds `max_chars` and return a
/// bounded notification string plus the stored [`ArtifactRef`].
pub async fn spill_notification_output(
    full_text: &str,
    max_chars: usize,
    blob_store: Option<&dyn BlobStore>,
) -> (String, Option<ArtifactRef>) {
    if full_text.chars().count() <= max_chars {
        return (full_text.to_string(), None);
    }
    let artifact_ref = match blob_store {
        Some(store) => store.put(full_text.as_bytes().to_vec()).await.ok(),
        None => None,
    };
    let bounded = truncate_notification_text(full_text, max_chars, artifact_ref.as_ref());
    (bounded, artifact_ref)
}
