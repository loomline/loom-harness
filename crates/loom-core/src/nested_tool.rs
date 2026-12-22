//! Host primitives for nested tool invocation (`ctx.execute_tool`).
//!
//! Hosts use a [`NestedToolTracker`] to enforce bounded depth, generate unique
//! call ids, attribute calls to their origin, and retain a bounded history of
//! started/finished/cancelled nested calls. The tracker is synchronous,
//! `Send + Sync`, and I/O-free; hosts and tool adapters own execution and
//! cancellation.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, LoomError};
use crate::message::{ContentBlock, ToolResult};
use crate::tool::ToolOrigin;

pub const DEFAULT_MAX_NESTED_TOOL_DEPTH: usize = 4;
pub const DEFAULT_MAX_NESTED_TOOL_RECORDS: usize = 64;
pub const DEFAULT_NESTED_PREVIEW_CHARS: usize = 256;

static NEXT_NESTED_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NestedToolLimits {
    pub max_depth: usize,
    pub max_records: usize,
    pub max_preview_chars: usize,
}

impl Default for NestedToolLimits {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_NESTED_TOOL_DEPTH,
            max_records: DEFAULT_MAX_NESTED_TOOL_RECORDS,
            max_preview_chars: DEFAULT_NESTED_PREVIEW_CHARS,
        }
    }
}

/// Request to begin a nested tool call. `parent_depth` is the depth of the
/// calling tool (0 for a top-level call), so the child depth is
/// `parent_depth + 1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NestedToolRequest {
    pub name: String,
    pub arguments: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
    pub parent_depth: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ToolOrigin>,
}

/// Parent reference passed down to a nested call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NestedCallParent {
    pub call_id: String,
    pub depth: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NestedToolCall {
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
    pub depth: usize,
    pub tool_name: String,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NestedToolStatus {
    Started,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NestedToolCallRecord {
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
    pub depth: usize,
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ToolOrigin>,
    pub status: NestedToolStatus,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<serde_json::Value>,
}

/// Bounded, thread-safe tracker for nested tool calls.
///
/// Active in-flight calls are tracked in `active_depths` separately from the
/// bounded history ring so `max_records` eviction can never let a deep call
/// reset its depth to zero.
pub struct NestedToolTracker {
    limits: NestedToolLimits,
    records: Mutex<VecDeque<NestedToolCallRecord>>,
    active_depths: Mutex<HashMap<String, usize>>,
}

impl NestedToolTracker {
    pub fn new() -> Self {
        Self::with_limits(NestedToolLimits::default())
    }

    pub fn with_limits(limits: NestedToolLimits) -> Self {
        Self {
            limits,
            records: Mutex::new(VecDeque::new()),
            active_depths: Mutex::new(HashMap::new()),
        }
    }

    pub fn limits(&self) -> NestedToolLimits {
        self.limits
    }

    /// Returns the authoritative nesting depth for an in-flight call id.
    pub fn active_depth(&self, call_id: &str) -> Option<usize> {
        self.active_depths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(call_id)
            .copied()
    }

    /// Register an active call id with its authoritative depth (for example
    /// top-level tool calls at depth 0).
    pub fn register_active_call(&self, call_id: impl Into<String>, depth: usize) {
        self.active_depths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(call_id.into(), depth);
    }

    /// Remove an active call id from `active_depths`.
    pub fn unregister_active_call(&self, call_id: &str) {
        self.active_depths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(call_id);
    }

    /// Validate a depth against the tracker's limit. Depth is zero-based and
    /// must be strictly less than `max_depth`.
    pub fn check_depth(&self, depth: usize) -> Result<(), LoomError> {
        self.check_depth_limit(depth, self.limits.max_depth)
    }

    fn check_depth_limit(&self, depth: usize, max_depth: usize) -> Result<(), LoomError> {
        if depth >= max_depth {
            return Err(depth_error(depth, max_depth));
        }
        Ok(())
    }

    /// Begin a nested call, record it as started, and return its unique id.
    pub fn begin(
        &self,
        parent: Option<&str>,
        depth: usize,
        tool_name: impl Into<String>,
        arguments: serde_json::Value,
        origin: Option<ToolOrigin>,
    ) -> Result<NestedToolCall, LoomError> {
        self.check_depth(depth)?;
        let seq = NEXT_NESTED_ID.fetch_add(1, Ordering::SeqCst);
        let call_id = match parent {
            Some(parent) => format!("{parent}:nested-{seq}"),
            None => format!("nested-{seq}"),
        };
        let tool_name = tool_name.into();
        let record = NestedToolCallRecord {
            call_id: call_id.clone(),
            parent_call_id: parent.map(str::to_string),
            depth,
            tool_name: tool_name.clone(),
            origin,
            status: NestedToolStatus::Started,
            is_error: false,
            seq,
            result_preview: None,
            structured_output: None,
        };
        {
            let mut active = self.active_depths.lock().unwrap_or_else(|e| e.into_inner());
            active.insert(call_id.clone(), depth);
        }
        {
            let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
            records.push_back(record);
            while records.len() > self.limits.max_records {
                records.pop_front();
            }
        }
        Ok(NestedToolCall {
            call_id,
            parent_call_id: parent.map(str::to_string),
            depth,
            tool_name,
            arguments,
        })
    }

    /// Resolve the child depth authoritatively from `parent_call_id` (using
    /// `active_depths`, never trusting caller JSON depth) and begin the call.
    pub fn begin_for_parent(
        &self,
        parent_call_id: Option<&str>,
        fallback_parent_depth: usize,
        tool_name: impl Into<String>,
        arguments: serde_json::Value,
        origin: Option<ToolOrigin>,
    ) -> Result<NestedToolCall, LoomError> {
        let parent_depth = match parent_call_id {
            Some(parent) => self.active_depth(parent).unwrap_or(fallback_parent_depth),
            None => fallback_parent_depth,
        };
        let depth = parent_depth.checked_add(1).ok_or_else(|| {
            LoomError::new(ErrorKind::InvalidRequest, "nested tool depth overflow")
        })?;
        self.begin(parent_call_id, depth, tool_name, arguments, origin)
    }

    /// Begin a nested call from a host request, incrementing parent depth and
    /// narrowing (never widening) the tracker depth limit. When
    /// `parent_call_id` is active in the tracker, the active depth is a floor
    /// so callers can never lower depth.
    pub fn begin_request(&self, request: NestedToolRequest) -> Result<NestedToolCall, LoomError> {
        let authoritative_parent_depth = request
            .parent_call_id
            .as_deref()
            .and_then(|parent| self.active_depth(parent))
            .map(|active| active.max(request.parent_depth))
            .unwrap_or(request.parent_depth);
        let depth = authoritative_parent_depth.checked_add(1).ok_or_else(|| {
            LoomError::new(ErrorKind::InvalidRequest, "nested tool depth overflow")
        })?;
        let max_depth = request
            .max_depth
            .map(|limit| limit.min(self.limits.max_depth))
            .unwrap_or(self.limits.max_depth);
        self.check_depth_limit(depth, max_depth)?;
        self.begin(
            request.parent_call_id.as_deref(),
            depth,
            request.name,
            request.arguments,
            request.origin,
        )
    }

    /// Mark a started call finished from its tool result. Returns false when
    /// the call id is unknown (for example evicted from the bounded history).
    pub fn finish(&self, call_id: &str, result: &ToolResult) -> bool {
        self.unregister_active_call(call_id);
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let Some(record) = records.iter_mut().find(|record| record.call_id == call_id) else {
            return false;
        };
        record.status = if result.error_kind_of() == Some(ErrorKind::Cancelled) {
            NestedToolStatus::Cancelled
        } else if result.is_error {
            NestedToolStatus::Failed
        } else {
            NestedToolStatus::Completed
        };
        record.is_error = result.is_error;
        record.result_preview = result_preview(result, self.limits.max_preview_chars);
        record.structured_output = result.structured_output().cloned();
        true
    }

    /// Mark a recorded call cancelled. Returns false when unknown.
    pub fn cancel(&self, call_id: &str) -> bool {
        self.unregister_active_call(call_id);
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let Some(record) = records.iter_mut().find(|record| record.call_id == call_id) else {
            return false;
        };
        record.status = NestedToolStatus::Cancelled;
        record.is_error = true;
        true
    }

    /// Recorded calls in chronological order (oldest first).
    pub fn records(&self) -> Vec<NestedToolCallRecord> {
        let records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        records.iter().cloned().collect()
    }

    pub fn record(&self, call_id: &str) -> Option<NestedToolCallRecord> {
        let records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        records
            .iter()
            .find(|record| record.call_id == call_id)
            .cloned()
    }
}

impl Default for NestedToolTracker {
    fn default() -> Self {
        Self::new()
    }
}

fn depth_error(depth: usize, max_depth: usize) -> LoomError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!("nested tool depth {depth} exceeds limit {max_depth}"),
    )
}

fn result_preview(result: &ToolResult, max_chars: usize) -> Option<String> {
    let text: String = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if text.is_empty() {
        return None;
    }
    let truncated: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        Some(format!("{truncated}..."))
    } else {
        Some(truncated)
    }
}

/// Fail with a cancellation error when `cancel` has been requested.
pub fn ensure_not_cancelled(cancel: &CancellationToken) -> Result<(), LoomError> {
    if cancel.is_cancelled() {
        Err(LoomError::cancel())
    } else {
        Ok(())
    }
}
