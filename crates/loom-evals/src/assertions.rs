//! Request-level context-engineering assertions evaluated over recorded
//! [`ModelRequest`] sequences.

use loom_compaction::{estimate_messages_tokens, estimate_request_tokens};
use loom_core::message::{ContentBlock, Message};
use loom_core::provider::ModelRequest;
use loom_core::tool::ToolDefinition;
use loom_testing::{WireProviderFormat, simulate_wire_cache};
use serde_json::{Value, json};

use crate::scenario::Expect;

const WIRE_PROVENANCE_OPEN_PREFIX: &str = "[context-item source=";
const WIRE_PROVENANCE_CLOSE_TAG: &str = "[/context-item]";

fn canonical_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn is_tool_prefix(prev: &[ToolDefinition], curr: &[ToolDefinition]) -> bool {
    if curr.len() < prev.len() {
        return false;
    }
    prev.iter()
        .zip(curr.iter())
        .all(|(a, b)| canonical_json(a) == canonical_json(b))
}

fn is_message_prefix(prev: &[Message], curr: &[Message]) -> bool {
    if curr.len() < prev.len() {
        return false;
    }
    prev.iter()
        .zip(curr.iter())
        .all(|(a, b)| canonical_json(a) == canonical_json(b))
}

/// Count consecutive request transitions where the S0-S2 prefix (`system`,
/// existing `tools`, or previously sent `messages`) diverged unexpectedly.
///
/// Tail-appended deferred tools (`prev.tools` is a prefix of `curr.tools`),
/// appended `messages`, and `ephemeral_tail` (S3) updates are expected and
/// never counted as divergences. Requests with `reprojection_attempt > 0`
/// represent explicit compaction re-projection epochs and are excluded.
pub fn count_non_epoch_prefix_divergences(requests: &[ModelRequest]) -> usize {
    let mut divergences = 0usize;
    for pair in requests.windows(2) {
        let (prev, curr) = (&pair[0], &pair[1]);
        if curr.reprojection_attempt > 0 {
            continue;
        }
        let s0_system_diverged = prev.system != curr.system;
        let s0_tools_diverged = !is_tool_prefix(&prev.tools, &curr.tools);
        let s12_messages_diverged = !is_message_prefix(&prev.messages, &curr.messages);
        if s0_system_diverged || s0_tools_diverged || s12_messages_diverged {
            divergences += 1;
        }
    }
    divergences
}

fn request_to_wire_json(request: &ModelRequest) -> Value {
    let input: Vec<Value> = request
        .all_messages()
        .map(|message| serde_json::to_value(message).unwrap_or(Value::Null))
        .collect();
    let tools: Vec<Value> = request
        .tools
        .iter()
        .map(|tool| serde_json::to_value(tool).unwrap_or(Value::Null))
        .collect();
    let mut body = serde_json::Map::new();
    if let Some(key) = &request.prompt_cache_key {
        body.insert("prompt_cache_key".to_string(), json!(key));
    }
    if let Some(system) = &request.system {
        body.insert("instructions".to_string(), json!(system));
    }
    if !tools.is_empty() {
        body.insert("tools".to_string(), Value::Array(tools));
    }
    body.insert("input".to_string(), Value::Array(input));
    Value::Object(body)
}

/// Simulate warm prefix cache hit ratio (`turn >= 1`) over recorded requests
/// using [`loom_testing::simulate_wire_cache`].
pub fn simulate_requests_warm_hit_ratio(requests: &[ModelRequest]) -> f64 {
    let wire_requests: Vec<Value> = requests.iter().map(request_to_wire_json).collect();
    simulate_wire_cache(WireProviderFormat::OpenAiResponses, &wire_requests, &[]).warm_hit_ratio
}

fn collect_blocks_text(blocks: &[ContentBlock], out: &mut String) {
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                if !out.is_empty() && !text.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
            ContentBlock::Hint { hint } => {
                if !out.is_empty() && !hint.is_empty() {
                    out.push('\n');
                }
                out.push_str(hint);
            }
            ContentBlock::ToolResult { content, .. } => collect_blocks_text(content, out),
            _ => {}
        }
    }
}

fn message_text(message: &Message) -> String {
    let mut out = String::new();
    collect_blocks_text(&message.content, &mut out);
    out
}

fn messages_text(messages: &[Message]) -> String {
    messages
        .iter()
        .map(message_text)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn has_real_error_tail_containing(requests: &[ModelRequest], needle: &str) -> bool {
    for request in requests {
        for message in &request.messages {
            for block in &message.content {
                if let ContentBlock::ToolResult {
                    is_error: true,
                    synthetic: false,
                    content,
                    ..
                } = block
                {
                    let mut text = String::new();
                    collect_blocks_text(content, &mut text);
                    if text.contains(needle) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Evaluate all request-level context-engineering expectations against recorded
/// [`ModelRequest`]s and return human-readable failure descriptions.
pub fn evaluate_request_assertions(requests: &[ModelRequest], expect: &Expect) -> Vec<String> {
    let mut failures = Vec::new();

    if let Some(limit) = expect.max_input_tokens {
        for (idx, request) in requests.iter().enumerate() {
            let estimated = estimate_request_tokens(request);
            if estimated > limit {
                failures.push(format!(
                    "max_input_tokens: request {idx} estimated {estimated} tokens > limit {limit}"
                ));
            }
        }
    }

    if let Some(limit) = expect.max_s3_tokens {
        for (idx, request) in requests.iter().enumerate() {
            let estimated = estimate_messages_tokens(&request.ephemeral_tail);
            if estimated > limit {
                failures.push(format!(
                    "max_s3_tokens: request {idx} ephemeral_tail estimated {estimated} tokens > limit {limit}"
                ));
            }
        }
    }

    if let Some(max_divergences) = expect.max_non_epoch_prefix_divergences {
        let observed = count_non_epoch_prefix_divergences(requests);
        if observed > max_divergences {
            failures.push(format!(
                "max_non_epoch_prefix_divergences: observed {observed} > limit {max_divergences}"
            ));
        }
    }

    for needle in &expect.require_s3_contains {
        let found = requests
            .iter()
            .any(|request| messages_text(&request.ephemeral_tail).contains(needle.as_str()));
        if !found {
            failures.push(format!(
                "require_s3_contains: no request ephemeral_tail contained {needle:?}"
            ));
        }
    }

    for needle in &expect.require_error_tail_contains {
        if !has_real_error_tail_containing(requests, needle) {
            failures.push(format!(
                "require_error_tail_contains: no non-synthetic error tool result contained {needle:?}"
            ));
        }
    }

    if let Some(require_provenance) = expect.require_wire_provenance {
        let any_envelope = requests.iter().any(|request| {
            let text = messages_text(&request.ephemeral_tail);
            text.contains(WIRE_PROVENANCE_OPEN_PREFIX) && text.contains(WIRE_PROVENANCE_CLOSE_TAG)
        });
        if require_provenance {
            if !any_envelope {
                failures.push(
                    "require_wire_provenance: expected `[context-item source=...]` envelope in ephemeral_tail, found none"
                        .to_string(),
                );
            } else {
                for (idx, request) in requests.iter().enumerate() {
                    for (msg_idx, msg) in request.ephemeral_tail.iter().enumerate() {
                        if msg.provenance.is_some() {
                            let text = message_text(msg);
                            if !text.contains(WIRE_PROVENANCE_OPEN_PREFIX)
                                || !text.contains(WIRE_PROVENANCE_CLOSE_TAG)
                            {
                                failures.push(format!(
                                    "require_wire_provenance: request {idx} ephemeral_tail[{msg_idx}] with provenance was missing wire envelope"
                                ));
                            }
                        }
                    }
                }
            }
        } else if any_envelope {
            failures.push(
                "require_wire_provenance: expected no `[context-item source=...]` envelope in ephemeral_tail, but found one"
                    .to_string(),
            );
        }
    }

    for needle in &expect.forbid_s0_contains {
        for (idx, request) in requests.iter().enumerate() {
            if request
                .system
                .as_deref()
                .is_some_and(|system| system.contains(needle.as_str()))
            {
                failures.push(format!(
                    "forbid_s0_contains: request {idx} system prompt contained forbidden substring {needle:?}"
                ));
            }
        }
    }

    if let Some(min_ratio) = expect.min_warm_cache_hit_ratio {
        let ratio = simulate_requests_warm_hit_ratio(requests);
        if ratio < min_ratio {
            failures.push(format!(
                "min_warm_cache_hit_ratio: observed {ratio:.4} < minimum {min_ratio:.4} across {} requests",
                requests.len()
            ));
        }
    }

    failures
}

#[cfg(test)]
mod tests {
    use loom_core::message::{ContextTrust, MessageProvenance, Role};

    use super::*;

    fn req_with(
        system: &str,
        messages: Vec<Message>,
        ephemeral_tail: Vec<Message>,
    ) -> ModelRequest {
        ModelRequest {
            model: "test-model".to_string(),
            system: Some(system.to_string()),
            messages,
            ephemeral_tail,
            prompt_cache_key: Some("session:test".to_string()),
            ..ModelRequest::default()
        }
    }

    #[test]
    fn prefix_divergence_allows_append_only_messages_and_s3_updates() {
        let r0 = req_with(
            "stable system prompt",
            vec![Message::user("step 1")],
            vec![Message::user("goal v1")],
        );
        let r1 = req_with(
            "stable system prompt",
            vec![
                Message::user("step 1"),
                Message::assistant_text("ok"),
                Message::user("step 2"),
            ],
            vec![Message::user("goal v2 changed")],
        );
        assert_eq!(count_non_epoch_prefix_divergences(&[r0, r1]), 0);
    }

    #[test]
    fn prefix_divergence_counts_system_and_history_mutations() {
        let r0 = req_with("sys a", vec![Message::user("original")], vec![]);
        let r1 = req_with("sys b", vec![Message::user("original")], vec![]);
        let r2 = req_with("sys b", vec![Message::user("rewritten")], vec![]);
        assert_eq!(count_non_epoch_prefix_divergences(&[r0, r1, r2]), 2);
    }

    #[test]
    fn evaluates_all_request_level_assertions_pass_and_fail() {
        let mut s3_msg = Message::user(
            "[context-item source=\"goal\" trust=\"trusted\" kind=\"goal\"]\nobjective: ship\n[/context-item]",
        );
        s3_msg.provenance = Some(MessageProvenance {
            source: "goal".to_string(),
            trust: ContextTrust::Trusted,
            kind: "goal".to_string(),
        });
        let err_msg = Message::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_call_id: "c1".to_string(),
                tool_name: Some("fail".to_string()),
                content: vec![ContentBlock::text("ROOT_CAUSE: disk full")],
                is_error: true,
                synthetic: false,
            }],
        );
        let r0 = req_with(
            "Stable S0 instructions for assistant.",
            vec![Message::user("start")],
            vec![s3_msg.clone()],
        );
        let r1 = req_with(
            "Stable S0 instructions for assistant.",
            vec![Message::user("start"), err_msg],
            vec![s3_msg],
        );

        let passing = Expect {
            max_input_tokens: Some(500),
            max_s3_tokens: Some(100),
            max_non_epoch_prefix_divergences: Some(0),
            require_s3_contains: vec!["objective: ship".to_string()],
            require_error_tail_contains: vec!["ROOT_CAUSE: disk full".to_string()],
            require_wire_provenance: Some(true),
            forbid_s0_contains: vec!["SECRET_LEAK".to_string()],
            min_warm_cache_hit_ratio: Some(0.1),
            ..Expect::default()
        };
        let failures = evaluate_request_assertions(&[r0.clone(), r1.clone()], &passing);
        assert!(failures.is_empty(), "unexpected failures: {failures:?}");

        let failing = Expect {
            max_input_tokens: Some(1),
            max_s3_tokens: Some(1),
            max_non_epoch_prefix_divergences: Some(0),
            require_s3_contains: vec!["missing-s3".to_string()],
            require_error_tail_contains: vec!["missing-err".to_string()],
            require_wire_provenance: Some(false),
            forbid_s0_contains: vec!["Stable S0".to_string()],
            min_warm_cache_hit_ratio: Some(0.9999),
            ..Expect::default()
        };
        let failures = evaluate_request_assertions(&[r0, r1], &failing);
        assert!(failures.iter().any(|f| f.starts_with("max_input_tokens:")));
        assert!(failures.iter().any(|f| f.starts_with("max_s3_tokens:")));
        assert!(
            failures
                .iter()
                .any(|f| f.starts_with("require_s3_contains:"))
        );
        assert!(
            failures
                .iter()
                .any(|f| f.starts_with("require_error_tail_contains:"))
        );
        assert!(
            failures
                .iter()
                .any(|f| f.starts_with("require_wire_provenance:"))
        );
        assert!(
            failures
                .iter()
                .any(|f| f.starts_with("forbid_s0_contains:"))
        );
        assert!(
            failures
                .iter()
                .any(|f| f.starts_with("min_warm_cache_hit_ratio:"))
        );
    }

    #[test]
    fn synthetic_errors_do_not_satisfy_require_error_tail_contains() {
        let synth_err = Message::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_call_id: "c1".to_string(),
                tool_name: Some("fail".to_string()),
                content: vec![ContentBlock::text("interrupted")],
                is_error: true,
                synthetic: true,
            }],
        );
        let req = req_with("sys", vec![synth_err], vec![]);
        let expect = Expect {
            require_error_tail_contains: vec!["interrupted".to_string()],
            ..Expect::default()
        };
        let failures = evaluate_request_assertions(&[req], &expect);
        assert_eq!(failures.len(), 1);
        assert!(failures[0].starts_with("require_error_tail_contains:"));
    }
}
