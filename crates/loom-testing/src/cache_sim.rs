//! Deterministic offline wire-JSON prefix cache simulator for Anthropic,
//! OpenAI Chat Completions, and OpenAI Responses request payloads.
//!
//! Operates directly on serialized `serde_json::Value` wire requests so tests
//! can verify provider request builders without introducing a Cargo dependency
//! cycle on `loom-providers`.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// Provider wire format simulated by [`simulate_wire_cache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireProviderFormat {
    /// Anthropic Messages API (`tools` -> `system` -> `messages` content blocks,
    /// explicit `cache_control` breakpoints).
    Anthropic,
    /// OpenAI Chat Completions (`system`/`developer` -> `tools` -> conversation
    /// `messages`, automatic prefix caching partitioned by `prompt_cache_key`).
    OpenAiChat,
    /// OpenAI Responses API (`instructions` -> `tools` -> `input`, automatic
    /// prefix caching partitioned by `prompt_cache_key`).
    OpenAiResponses,
}

/// Per-turn prefix cache accounting produced by [`simulate_wire_cache`].
#[derive(Debug, Clone, PartialEq)]
pub struct TurnCacheStats {
    pub turn: usize,
    /// Total canonical wire bytes in the cacheable prefix for this request.
    pub total_prefix_units: usize,
    /// Canonical wire bytes served from prior cached turns.
    pub cached_units: usize,
    /// Canonical wire bytes computed fresh on this turn.
    pub uncached_units: usize,
    /// `cached_units / total_prefix_units` (or `0.0` when total is zero).
    pub hit_ratio: f64,
    /// `prompt_cache_key` observed on the wire request, if present and non-empty.
    pub cache_key: Option<String>,
    /// Canonical byte offsets where explicit `cache_control` breakpoints ended
    /// (Anthropic only; empty for automatic-caching providers).
    pub breakpoint_positions: Vec<usize>,
    /// Number of `cache_control` breakpoints that landed on a block matching
    /// any caller-supplied S3 marker (Anthropic only).
    pub s3_breakpoint_violations: usize,
}

/// Aggregate simulation report across a multi-turn wire request sequence.
#[derive(Debug, Clone, PartialEq)]
pub struct CacheSimulationReport {
    pub turns: Vec<TurnCacheStats>,
    /// Aggregate prefix cache hit ratio over warm turns (`turn >= 1`), weighted
    /// by each turn's `total_prefix_units`. `0.0` when fewer than 2 turns exist.
    pub warm_hit_ratio: f64,
    pub total_s3_breakpoint_violations: usize,
    pub cache_key_changes: usize,
}

/// Simulate wire-level prefix caching across a sequence of serialized provider
/// request bodies.
///
/// `s3_markers` lists substrings that identify ephemeral S3 tail blocks (such as
/// dynamic reminders); on Anthropic, any `cache_control` breakpoint attached to
/// a block containing one of these markers increments
/// `s3_breakpoint_violations`.
pub fn simulate_wire_cache(
    format: WireProviderFormat,
    requests: &[Value],
    s3_markers: &[&str],
) -> CacheSimulationReport {
    match format {
        WireProviderFormat::Anthropic => simulate_anthropic(requests, s3_markers),
        WireProviderFormat::OpenAiChat => simulate_openai(requests, extract_openai_chat_segments),
        WireProviderFormat::OpenAiResponses => {
            simulate_openai(requests, extract_openai_responses_segments)
        }
    }
}

fn canonical_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn strip_cache_control(value: &Value) -> Value {
    match value {
        Value::Object(map) if map.contains_key("cache_control") => {
            let mut stripped = map.clone();
            stripped.remove("cache_control");
            Value::Object(stripped)
        }
        other => other.clone(),
    }
}

fn has_cache_control(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|obj| obj.contains_key("cache_control"))
}

fn matches_s3_marker(canonical_block: &str, s3_markers: &[&str]) -> bool {
    s3_markers
        .iter()
        .any(|marker| !marker.is_empty() && canonical_block.contains(marker))
}

fn simulate_anthropic(requests: &[Value], s3_markers: &[&str]) -> CacheSimulationReport {
    let mut cached_prefixes: HashSet<Vec<u8>> = HashSet::new();
    let mut turns = Vec::with_capacity(requests.len());
    let mut total_s3_breakpoint_violations = 0usize;

    for (turn, request) in requests.iter().enumerate() {
        let mut prefix_bytes = Vec::new();
        let mut boundaries = Vec::new();
        let mut breakpoint_positions = Vec::new();
        let mut s3_breakpoint_violations = 0usize;

        // Anthropic prefix order: tools -> system -> messages (per content block).
        if let Some(tools) = request.get("tools").and_then(Value::as_array) {
            for tool in tools {
                let is_bp = has_cache_control(tool);
                let canonical = canonical_json(&strip_cache_control(tool));
                if is_bp && matches_s3_marker(&canonical, s3_markers) {
                    s3_breakpoint_violations += 1;
                }
                prefix_bytes.extend_from_slice(b"T:");
                prefix_bytes.extend_from_slice(canonical.as_bytes());
                prefix_bytes.push(b'\n');
                let end = prefix_bytes.len();
                boundaries.push(end);
                if is_bp {
                    breakpoint_positions.push(end);
                }
            }
        }

        if let Some(system) = request.get("system") {
            match system {
                Value::Array(blocks) => {
                    for block in blocks {
                        let is_bp = has_cache_control(block);
                        let canonical = canonical_json(&strip_cache_control(block));
                        if is_bp && matches_s3_marker(&canonical, s3_markers) {
                            s3_breakpoint_violations += 1;
                        }
                        prefix_bytes.extend_from_slice(b"S:");
                        prefix_bytes.extend_from_slice(canonical.as_bytes());
                        prefix_bytes.push(b'\n');
                        let end = prefix_bytes.len();
                        boundaries.push(end);
                        if is_bp {
                            breakpoint_positions.push(end);
                        }
                    }
                }
                Value::String(text) if !text.is_empty() => {
                    let canonical = canonical_json(&Value::String(text.clone()));
                    prefix_bytes.extend_from_slice(b"S:");
                    prefix_bytes.extend_from_slice(canonical.as_bytes());
                    prefix_bytes.push(b'\n');
                    boundaries.push(prefix_bytes.len());
                }
                _ => {}
            }
        }

        if let Some(messages) = request.get("messages").and_then(Value::as_array) {
            for message in messages {
                let role = message.get("role").and_then(Value::as_str).unwrap_or("");
                match message.get("content") {
                    Some(Value::Array(blocks)) => {
                        for block in blocks {
                            let is_bp = has_cache_control(block);
                            let canonical = canonical_json(&strip_cache_control(block));
                            if is_bp && matches_s3_marker(&canonical, s3_markers) {
                                s3_breakpoint_violations += 1;
                            }
                            prefix_bytes.extend_from_slice(b"M:");
                            prefix_bytes.extend_from_slice(role.as_bytes());
                            prefix_bytes.push(b':');
                            prefix_bytes.extend_from_slice(canonical.as_bytes());
                            prefix_bytes.push(b'\n');
                            let end = prefix_bytes.len();
                            boundaries.push(end);
                            if is_bp {
                                breakpoint_positions.push(end);
                            }
                        }
                    }
                    Some(Value::String(text)) => {
                        let canonical = canonical_json(&Value::String(text.clone()));
                        prefix_bytes.extend_from_slice(b"M:");
                        prefix_bytes.extend_from_slice(role.as_bytes());
                        prefix_bytes.push(b':');
                        prefix_bytes.extend_from_slice(canonical.as_bytes());
                        prefix_bytes.push(b'\n');
                        boundaries.push(prefix_bytes.len());
                    }
                    _ => {}
                }
            }
        }

        let total_prefix_units = prefix_bytes.len();
        let mut cached_units = 0usize;
        if !breakpoint_positions.is_empty() {
            for &end in boundaries.iter().rev() {
                if cached_prefixes.contains(&prefix_bytes[..end]) {
                    cached_units = end;
                    break;
                }
            }
            for &bp in &breakpoint_positions {
                cached_prefixes.insert(prefix_bytes[..bp].to_vec());
            }
        }

        let uncached_units = total_prefix_units.saturating_sub(cached_units);
        let hit_ratio = ratio(cached_units, total_prefix_units);
        total_s3_breakpoint_violations += s3_breakpoint_violations;

        turns.push(TurnCacheStats {
            turn,
            total_prefix_units,
            cached_units,
            uncached_units,
            hit_ratio,
            cache_key: None,
            breakpoint_positions,
            s3_breakpoint_violations,
        });
    }

    finalize_report(turns, total_s3_breakpoint_violations, 0)
}

fn extract_prompt_cache_key(request: &Value) -> Option<String> {
    request
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
}

fn extract_openai_chat_segments(request: &Value) -> Vec<String> {
    let mut segments = Vec::new();
    let messages = request
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // Leading system/developer instructions sit at the front of the cached
    // prefix, followed by tool schemas, then the conversation transcript.
    let mut idx = 0;
    while idx < messages.len() {
        let role = messages[idx]
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("");
        if role == "system" || role == "developer" {
            segments.push(format!("S:{}", canonical_json(&messages[idx])));
            idx += 1;
        } else {
            break;
        }
    }

    if let Some(tools) = request.get("tools").and_then(Value::as_array) {
        for tool in tools {
            segments.push(format!("T:{}", canonical_json(tool)));
        }
    }

    for message in &messages[idx..] {
        segments.push(format!("M:{}", canonical_json(message)));
    }

    segments
}

fn extract_openai_responses_segments(request: &Value) -> Vec<String> {
    let mut segments = Vec::new();
    if let Some(instructions) = request.get("instructions")
        && !instructions.is_null()
    {
        segments.push(format!("I:{}", canonical_json(instructions)));
    }
    if let Some(tools) = request.get("tools").and_then(Value::as_array) {
        for tool in tools {
            segments.push(format!("T:{}", canonical_json(tool)));
        }
    }
    if let Some(input) = request.get("input").and_then(Value::as_array) {
        for item in input {
            segments.push(format!("N:{}", canonical_json(item)));
        }
    }
    segments
}

fn matching_prefix_units(current: &[String], prior: &[String]) -> usize {
    let mut matched = 0usize;
    for (a, b) in current.iter().zip(prior.iter()) {
        if a == b {
            matched += a.len();
        } else {
            break;
        }
    }
    matched
}

fn simulate_openai(
    requests: &[Value],
    extract_segments: fn(&Value) -> Vec<String>,
) -> CacheSimulationReport {
    let mut buckets: HashMap<Option<String>, Vec<Vec<String>>> = HashMap::new();
    let mut turns = Vec::with_capacity(requests.len());
    let mut prev_key: Option<Option<String>> = None;
    let mut cache_key_changes = 0usize;

    for (turn, request) in requests.iter().enumerate() {
        let cache_key = extract_prompt_cache_key(request);
        if let Some(previous) = &prev_key
            && previous != &cache_key
        {
            cache_key_changes += 1;
        }
        prev_key = Some(cache_key.clone());

        let segments = extract_segments(request);
        let total_prefix_units: usize = segments.iter().map(String::len).sum();
        let entry = buckets.entry(cache_key.clone()).or_default();
        let cached_units = entry
            .iter()
            .map(|prior| matching_prefix_units(&segments, prior))
            .max()
            .unwrap_or(0);
        entry.push(segments);

        let uncached_units = total_prefix_units.saturating_sub(cached_units);
        let hit_ratio = ratio(cached_units, total_prefix_units);

        turns.push(TurnCacheStats {
            turn,
            total_prefix_units,
            cached_units,
            uncached_units,
            hit_ratio,
            cache_key,
            breakpoint_positions: Vec::new(),
            s3_breakpoint_violations: 0,
        });
    }

    finalize_report(turns, 0, cache_key_changes)
}

fn ratio(cached: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        cached as f64 / total as f64
    }
}

fn finalize_report(
    turns: Vec<TurnCacheStats>,
    total_s3_breakpoint_violations: usize,
    cache_key_changes: usize,
) -> CacheSimulationReport {
    let (warm_cached, warm_total) = turns
        .iter()
        .skip(1)
        .fold((0usize, 0usize), |(c, t), stats| {
            (c + stats.cached_units, t + stats.total_prefix_units)
        });
    CacheSimulationReport {
        turns,
        warm_hit_ratio: ratio(warm_cached, warm_total),
        total_s3_breakpoint_violations,
        cache_key_changes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn anthropic_detects_s3_breakpoint_violation_and_prefix_miss() {
        let bad_turn0 = json!({
            "tools": [{"name": "read", "description": "Read", "input_schema": {}, "cache_control": {"type": "ephemeral"}}],
            "system": [{"type": "text", "text": "system", "cache_control": {"type": "ephemeral"}}],
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "s2 user message"},
                    {"type": "text", "text": "[s3-reminder] step=0", "cache_control": {"type": "ephemeral"}}
                ]
            }]
        });
        let bad_turn1 = json!({
            "tools": [{"name": "read", "description": "Read", "input_schema": {}, "cache_control": {"type": "ephemeral"}}],
            "system": [{"type": "text", "text": "system", "cache_control": {"type": "ephemeral"}}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "s2 user message"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "reply"}]},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "s2 turn 1"},
                        {"type": "text", "text": "[s3-reminder] step=1", "cache_control": {"type": "ephemeral"}}
                    ]
                }
            ]
        });

        let report = simulate_wire_cache(
            WireProviderFormat::Anthropic,
            &[bad_turn0, bad_turn1],
            &["[s3-reminder]"],
        );
        assert_eq!(report.total_s3_breakpoint_violations, 2);
        assert_eq!(report.turns[0].s3_breakpoint_violations, 1);
        assert_eq!(report.turns[1].s3_breakpoint_violations, 1);
        // Because the turn-0 message breakpoint sat on the ephemeral S3 block,
        // turn 1 only hits the system breakpoint, not `s2 user message`.
        assert_eq!(
            report.turns[1].cached_units,
            report.turns[1].breakpoint_positions[1]
        );
    }

    #[test]
    fn openai_tracks_cache_key_changes_and_partitions_buckets() {
        let req0 = json!({
            "prompt_cache_key": "session:a",
            "instructions": "stable system instructions",
            "tools": [{"type": "function", "name": "read"}],
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hello"}]}]
        });
        let req1 = json!({
            "prompt_cache_key": "session:b",
            "instructions": "stable system instructions",
            "tools": [{"type": "function", "name": "read"}],
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "hello"}]},
                {"role": "assistant", "content": [{"type": "output_text", "text": "hi"}]}
            ]
        });
        let report = simulate_wire_cache(WireProviderFormat::OpenAiResponses, &[req0, req1], &[]);
        assert_eq!(report.cache_key_changes, 1);
        assert_eq!(
            report.turns[1].cached_units, 0,
            "switching prompt_cache_key must isolate cache buckets"
        );
    }

    #[test]
    fn empty_requests_yields_zero_report() {
        for format in [
            WireProviderFormat::Anthropic,
            WireProviderFormat::OpenAiChat,
            WireProviderFormat::OpenAiResponses,
        ] {
            let report = simulate_wire_cache(format, &[], &[]);
            assert!(report.turns.is_empty());
            assert_eq!(report.warm_hit_ratio, 0.0);
            assert_eq!(report.total_s3_breakpoint_violations, 0);
            assert_eq!(report.cache_key_changes, 0);
        }
    }
}
