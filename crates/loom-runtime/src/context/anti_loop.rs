//! Optional tiered error-aware anti-loop S3 contributor.
//!
//! Detects consecutive identical tool executions directly from the current
//! request's S1+S2 transcript and emits one concise advisory [`ContextItem`]
//! in S3 (`ephemeral_tail`). Never mutates historical messages, never blocks
//! execution, and is fully configurable or disableable by any host.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    ContentBlock, ContextItem, ContextTrust, Hook, LoomError, Message, MessageProvenance,
    RequestContext, Role,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::epoch::sha256_hex;

/// S3 priority assigned to anti-loop nudges (above reminders and retrieval,
/// below plan and goal items so anti-loop guidance survives reminder eviction).
pub const PRIORITY_ANTI_LOOP: u8 = 65;

const ANTI_LOOP_SOURCE: &str = "runtime:anti_loop";
const ANTI_LOOP_KIND: &str = "anti_loop";

/// Configuration for [`AntiLoopHook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntiLoopConfig {
    /// When `false`, [`AntiLoopHook`] emits nothing.
    pub enabled: bool,
    /// Consecutive identical error tool executions required before nudging
    /// (default `2`). `0` disables error-tier detection.
    pub error_threshold: usize,
    /// Consecutive identical non-error tool executions required before nudging
    /// (default `4`). `0` disables non-error-tier detection.
    pub non_error_threshold: usize,
    /// Maximum number of recent tool executions inspected (default `16`).
    pub window_size: usize,
}

impl Default for AntiLoopConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            error_threshold: 2,
            non_error_threshold: 4,
            window_size: 16,
        }
    }
}

impl AntiLoopConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_error_threshold(mut self, threshold: usize) -> Self {
        self.error_threshold = threshold;
        self
    }

    pub fn with_non_error_threshold(mut self, threshold: usize) -> Self {
        self.non_error_threshold = threshold;
        self
    }

    pub fn with_window_size(mut self, window_size: usize) -> Self {
        self.window_size = window_size;
        self
    }
}

/// Stateless S3 hook that nudges the model when recent tool calls repeat with
/// identical canonical arguments, output digest, and error status.
#[derive(Debug, Clone, Copy, Default)]
pub struct AntiLoopHook {
    config: AntiLoopConfig,
}

impl AntiLoopHook {
    pub fn new(config: AntiLoopConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> AntiLoopConfig {
        self.config
    }

    /// Inspect `messages` and return an advisory S3 [`ContextItem`] when the
    /// trailing identical tool-execution run crosses the configured threshold.
    pub fn detect(&self, messages: &[Message]) -> Option<ContextItem> {
        detect_loop(messages, self.config)
    }
}

#[async_trait]
impl Hook for AntiLoopHook {
    async fn request_context(
        &self,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        Ok(self.detect(context.messages).into_iter().collect())
    }
}

/// Internal runtime wrapper backed by a live-mutable [`AntiLoopConfig`] slot
/// on [`crate::RuntimeSession`].
pub(crate) struct RuntimeAntiLoopHook {
    config: Arc<Mutex<AntiLoopConfig>>,
}

impl RuntimeAntiLoopHook {
    pub(crate) fn new(config: Arc<Mutex<AntiLoopConfig>>) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Hook for RuntimeAntiLoopHook {
    async fn request_context(
        &self,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        let cfg = *self.config.lock().unwrap_or_else(|e| e.into_inner());
        Ok(detect_loop(context.messages, cfg).into_iter().collect())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ToolExecutionKey {
    tool_name: String,
    args_hash: String,
    output_digest: String,
    is_error: bool,
}

fn detect_loop(messages: &[Message], config: AntiLoopConfig) -> Option<ContextItem> {
    if !config.enabled || config.window_size == 0 {
        return None;
    }

    let mut calls: HashMap<&str, (&str, &Value)> = HashMap::new();
    let mut executions: Vec<ToolExecutionKey> = Vec::new();
    let mut last_result_msg_idx: Option<usize> = None;

    for (msg_idx, message) in messages.iter().enumerate() {
        for block in &message.content {
            match block {
                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    calls.insert(id.as_str(), (name.as_str(), arguments));
                }
                ContentBlock::ToolResult {
                    tool_call_id,
                    tool_name,
                    content,
                    is_error,
                    synthetic,
                    ..
                } => {
                    if *synthetic {
                        continue;
                    }
                    let (resolved_name, args_value) = match calls.get(tool_call_id.as_str()) {
                        Some((name, args)) => (*name, Some(*args)),
                        None => (tool_name.as_deref().unwrap_or("unknown"), None),
                    };
                    let args_hash = canonical_value_digest(args_value.unwrap_or(&Value::Null));
                    let output_digest = canonical_blocks_digest(content);
                    executions.push(ToolExecutionKey {
                        tool_name: resolved_name.to_string(),
                        args_hash,
                        output_digest,
                        is_error: *is_error,
                    });
                    last_result_msg_idx = Some(msg_idx);
                }
                _ => {}
            }
        }
    }

    // If a plain assistant turn ended after the last tool execution (e.g. a
    // previous turn completed and the user started a fresh turn), do not carry
    // over a stale loop warning before the model acts in the new turn.
    let last_idx = last_result_msg_idx?;
    let turn_ended_after_tools = messages[last_idx + 1..].iter().any(|message| {
        message.role == Role::Assistant
            && !message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
    });
    if turn_ended_after_tools {
        return None;
    }

    let start = executions.len().saturating_sub(config.window_size);
    let window = &executions[start..];
    let latest = window.last()?;
    let count = window
        .iter()
        .rev()
        .take_while(|exec| *exec == latest)
        .count();

    let threshold = if latest.is_error {
        config.error_threshold
    } else {
        config.non_error_threshold
    };
    if threshold == 0 || count < threshold {
        return None;
    }

    let outcome = if latest.is_error {
        "returned the same error"
    } else {
        "returned unchanged output"
    };
    let text = format!(
        "Loop detected: tool `{}` was called {} consecutive times with identical arguments and {}. \
         Re-examine your assumptions, inspect the inputs or output carefully, and try a different strategy instead of repeating the same call.",
        latest.tool_name, count, outcome
    );

    Some(
        ContextItem::new(
            vec![ContentBlock::text(text)],
            MessageProvenance {
                source: ANTI_LOOP_SOURCE.to_string(),
                trust: ContextTrust::Trusted,
                kind: ANTI_LOOP_KIND.to_string(),
            },
        )
        .with_priority(PRIORITY_ANTI_LOOP)
        .with_dedupe_key(ANTI_LOOP_SOURCE),
    )
}

fn canonical_value_digest(value: &Value) -> String {
    let mut buf = Vec::new();
    write_canonical_json(value, &mut buf);
    sha256_hex(&buf)
}

fn canonical_blocks_digest(blocks: &[ContentBlock]) -> String {
    match serde_json::to_value(blocks) {
        Ok(value) => canonical_value_digest(&value),
        Err(_) => {
            let bytes = serde_json::to_vec(blocks).unwrap_or_default();
            sha256_hex(&bytes)
        }
    }
}

/// Deterministic canonical JSON encoder (object keys sorted alphabetically) so
/// key ordering stays stable regardless of Cargo feature unification on
/// `serde_json`.
fn write_canonical_json(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_unstable_by_key(|(k, _)| *k);
            out.push(b'{');
            for (idx, (k, v)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                if let Ok(encoded_key) = serde_json::to_vec(k) {
                    out.extend_from_slice(&encoded_key);
                }
                out.push(b':');
                write_canonical_json(v, out);
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out);
            }
            out.push(b']');
        }
        other => {
            if let Ok(encoded) = serde_json::to_vec(other) {
                out.extend_from_slice(&encoded);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn call_and_result(
        id: &str,
        name: &str,
        args: Value,
        output: &str,
        is_error: bool,
        synthetic: bool,
    ) -> [Message; 2] {
        let result = if synthetic {
            ContentBlock::synthetic_tool_result(
                id,
                Some(name.to_string()),
                vec![ContentBlock::text(output)],
                is_error,
            )
        } else {
            ContentBlock::tool_result(
                id,
                Some(name.to_string()),
                vec![ContentBlock::text(output)],
                is_error,
            )
        };
        [
            Message::assistant(vec![ContentBlock::tool_call(id, name, args)]),
            Message::tool_results(vec![result]),
        ]
    }

    #[test]
    fn canonical_json_hash_ignores_object_key_insertion_order() {
        let a: Value = serde_json::from_str(r#"{"z":1,"a":{"d":4,"c":3}}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"a":{"c":3,"d":4},"z":1}"#).unwrap();
        assert_eq!(canonical_value_digest(&a), canonical_value_digest(&b));
    }

    #[test]
    fn ignores_synthetic_tool_results() {
        let hook = AntiLoopHook::default();
        let mut messages = vec![Message::user("go")];
        messages.extend(call_and_result(
            "c1",
            "run",
            json!({"a": 1}),
            "err",
            true,
            false,
        ));
        messages.extend(call_and_result(
            "c2",
            "run",
            json!({"a": 1}),
            "err",
            true,
            true,
        ));
        assert!(hook.detect(&messages).is_none());
    }

    #[test]
    fn respects_window_size_and_disabled_config() {
        let mut messages = vec![Message::user("go")];
        for i in 0..4 {
            messages.extend(call_and_result(
                &format!("c{i}"),
                "poll",
                json!({}),
                "pending",
                false,
                false,
            ));
        }
        assert!(AntiLoopHook::default().detect(&messages).is_some());
        assert!(
            AntiLoopHook::new(AntiLoopConfig::default().with_window_size(3))
                .detect(&messages)
                .is_none()
        );
        assert!(
            AntiLoopHook::new(AntiLoopConfig::disabled())
                .detect(&messages)
                .is_none()
        );
    }

    #[test]
    fn does_not_carry_stale_loop_warning_into_new_user_turn() {
        let hook = AntiLoopHook::default();
        let mut messages = vec![Message::user("turn 1")];
        messages.extend(call_and_result(
            "c1",
            "fail",
            json!({}),
            "boom",
            true,
            false,
        ));
        messages.extend(call_and_result(
            "c2",
            "fail",
            json!({}),
            "boom",
            true,
            false,
        ));
        assert!(hook.detect(&messages).is_some());

        messages.push(Message::assistant_text("giving up on turn 1"));
        messages.push(Message::user("start a different task"));
        assert!(hook.detect(&messages).is_none());
    }
}
