//! Request-level and [`ContextReport`]-level context-engineering assertions
//! evaluated over recorded [`ModelRequest`] and [`ContextReport`] sequences.

use std::sync::{Arc, Mutex};

use loom_compaction::{estimate_messages_tokens, estimate_request_tokens};
use loom_core::message::{ContentBlock, Message};
use loom_core::provider::ModelRequest;
use loom_core::tool::ToolDefinition;
use loom_providers::build_openai_responses_request;
use loom_runtime::{ContextReport, ContextReportObserver};
use loom_testing::{WireProviderFormat, simulate_wire_cache};
use serde_json::Value;

use crate::scenario::Expect;

/// Recorded model requests and per-request [`ContextReport`]s for one eval run.
#[derive(Debug, Clone, Default)]
pub struct EvalTranscript {
    pub requests: Vec<ModelRequest>,
    pub reports: Vec<ContextReport>,
}

/// Thread-safe [`ContextReportObserver`] capturing reports for eval assertions.
#[derive(Debug, Default)]
pub struct EvalReportCollector {
    reports: Mutex<Vec<ContextReport>>,
}

impl EvalReportCollector {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn len(&self) -> usize {
        self.reports.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn reports(&self) -> Vec<ContextReport> {
        self.reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn reports_since(&self, start: usize) -> Vec<ContextReport> {
        let guard = self.reports.lock().unwrap_or_else(|e| e.into_inner());
        if start >= guard.len() {
            Vec::new()
        } else {
            guard[start..].to_vec()
        }
    }

    pub fn clear(&self) {
        self.reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl ContextReportObserver for EvalReportCollector {
    fn on_report(&self, report: &ContextReport) {
        self.reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(report.clone());
    }
}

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

/// Simulate warm prefix cache hit ratio (`turn >= 1`) over recorded requests
/// using the real OpenAI Responses wire encoder and
/// [`loom_testing::simulate_wire_cache`].
pub fn simulate_requests_warm_hit_ratio(requests: &[ModelRequest]) -> f64 {
    let wire_requests: Vec<Value> = requests
        .iter()
        .map(|request| build_openai_responses_request(request).unwrap_or(Value::Null))
        .collect();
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

fn has_report_only_expectations(expect: &Expect) -> bool {
    expect.max_total_estimated_tokens.is_some()
        || expect.min_context_epoch.is_some()
        || expect.max_context_epoch.is_some()
        || !expect.expect_epoch_switch_reason.is_empty()
        || !expect.require_s3_source.is_empty()
        || expect.max_unexpected_divergences.is_some()
        || expect.min_s3_dropped_count.is_some()
        || expect.min_s3_trimmed_count.is_some()
}

/// Evaluate all [`ContextReport`]-backed expectations against recorded reports
/// and return human-readable failure descriptions.
pub fn evaluate_context_report_assertions(
    reports: &[ContextReport],
    expect: &Expect,
) -> Vec<String> {
    let mut failures = Vec::new();
    let requires_reports = has_report_only_expectations(expect);
    if reports.is_empty() {
        if requires_reports {
            failures.push(
                "context_reports: expected ContextReport assertions, but no ContextReports were recorded"
                    .to_string(),
            );
        }
        return failures;
    }

    if let Some(limit) = expect.max_s3_tokens {
        for (idx, report) in reports.iter().enumerate() {
            if report.s3_estimated_tokens > limit {
                failures.push(format!(
                    "max_s3_tokens: report {idx} s3_estimated_tokens {} > limit {limit}",
                    report.s3_estimated_tokens
                ));
            }
        }
    }

    if let Some(limit) = expect.max_total_estimated_tokens {
        for (idx, report) in reports.iter().enumerate() {
            if report.total_estimated_tokens > limit {
                failures.push(format!(
                    "max_total_estimated_tokens: report {idx} total_estimated_tokens {} > limit {limit}",
                    report.total_estimated_tokens
                ));
            }
        }
    }

    if let Some(min_epoch) = expect.min_context_epoch {
        let observed = reports
            .iter()
            .map(|report| report.context_epoch)
            .max()
            .unwrap_or(0);
        if observed < min_epoch {
            failures.push(format!(
                "min_context_epoch: max observed context_epoch {observed} < minimum {min_epoch}"
            ));
        }
    }

    if let Some(max_epoch) = expect.max_context_epoch {
        for (idx, report) in reports.iter().enumerate() {
            if report.context_epoch > max_epoch {
                failures.push(format!(
                    "max_context_epoch: report {idx} context_epoch {} > limit {max_epoch}",
                    report.context_epoch
                ));
            }
        }
    }

    for expected_reason in &expect.expect_epoch_switch_reason {
        let seen = reports
            .iter()
            .any(|report| report.epoch_switch_reason == Some(*expected_reason));
        if !seen {
            failures.push(format!(
                "expect_epoch_switch_reason: no ContextReport recorded epoch_switch_reason {expected_reason:?}"
            ));
        }
    }

    for source in &expect.require_s3_source {
        let seen = reports
            .iter()
            .any(|report| report.s3_sources.iter().any(|entry| entry == source));
        if !seen {
            failures.push(format!(
                "require_s3_source: no ContextReport recorded s3_sources containing {source:?}"
            ));
        }
    }

    if let Some(limit) = expect.max_unexpected_divergences {
        let observed = reports
            .iter()
            .filter(|report| report.first_unexpected_divergence.is_some())
            .count();
        if observed > limit {
            failures.push(format!(
                "max_unexpected_divergences: observed {observed} > limit {limit}"
            ));
        }
    }

    if let Some(min_dropped) = expect.min_s3_dropped_count {
        let observed: usize = reports.iter().map(|report| report.s3_dropped_count).sum();
        if observed < min_dropped {
            failures.push(format!(
                "min_s3_dropped_count: total s3_dropped_count {observed} < minimum {min_dropped}"
            ));
        }
    }

    if let Some(min_trimmed) = expect.min_s3_trimmed_count {
        let observed: usize = reports.iter().map(|report| report.s3_trimmed_count).sum();
        if observed < min_trimmed {
            failures.push(format!(
                "min_s3_trimmed_count: total s3_trimmed_count {observed} < minimum {min_trimmed}"
            ));
        }
    }

    failures
}

/// Evaluate both request-level and [`ContextReport`]-level assertions over an
/// [`EvalTranscript`].
pub fn evaluate_transcript_assertions(transcript: &EvalTranscript, expect: &Expect) -> Vec<String> {
    let mut failures = evaluate_request_assertions(&transcript.requests, expect);
    failures.extend(evaluate_context_report_assertions(
        &transcript.reports,
        expect,
    ));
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
                failure: None,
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
                failure: None,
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

    #[test]
    fn context_report_assertions_fail_closed_when_reports_missing_and_check_all_fields() {
        use loom_runtime::EpochSwitchReason;

        let empty_expect = Expect {
            min_context_epoch: Some(1),
            ..Expect::default()
        };
        let missing = evaluate_context_report_assertions(&[], &empty_expect);
        assert_eq!(missing.len(), 1);
        assert!(missing[0].starts_with("context_reports:"));

        let collector = EvalReportCollector::new();
        collector.on_report(&ContextReport {
            context_epoch: 2,
            epoch_switch_reason: Some(EpochSwitchReason::Microcompact),
            epoch_switch: None,
            s0_estimated_tokens: 100,
            s1_estimated_tokens: 0,
            s2_estimated_tokens: 200,
            s3_estimated_tokens: 150,
            total_estimated_tokens: 450,
            input_limit: Some(8_000),
            soft_limit: Some(6_000),
            s3_sources: vec!["ext:goal".to_string(), "runtime:loop_guard".to_string()],
            s3_trimmed_count: 1,
            s3_dropped_count: 2,
            system_digest: "sys".to_string(),
            tool_schema_digest: "tools".to_string(),
            stable_prefix_hash: "prefix".to_string(),
            lcp_bytes: 100,
            prefix_lcp_ratio: Some(0.95),
            first_unexpected_divergence: None,
            tool_activation_extended: false,
            microcompacted_count: 1,
            omitted_media_count: 0,
            input_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_hit_ratio: None,
            missed_cache_tokens: None,
            prev_prompt_tokens: None,
            session_cache_read_tokens: None,
            session_prompt_tokens: None,
            session_missed_cache_tokens: None,
            cache_miss: None,
            cold_start_or_ttl: false,
            hook_summary: None,
            middleware_report: None,
            error_evidence_count: 0,
            last_error_kind: None,
            retry_count: 0,
            loop_nudge_count: 0,
            loop_escalation_count: 0,
            synthetic_tool_result_count: 0,
            compaction_failure_count: 0,
            compaction_thrash_count: 0,
        });
        let reports = collector.reports();

        let passing = Expect {
            max_s3_tokens: Some(200),
            max_total_estimated_tokens: Some(500),
            min_context_epoch: Some(2),
            max_context_epoch: Some(2),
            expect_epoch_switch_reason: vec![EpochSwitchReason::Microcompact],
            require_s3_source: vec!["ext:goal".to_string()],
            max_unexpected_divergences: Some(0),
            min_s3_dropped_count: Some(2),
            min_s3_trimmed_count: Some(1),
            ..Expect::default()
        };
        assert!(evaluate_context_report_assertions(&reports, &passing).is_empty());

        let failing = Expect {
            max_s3_tokens: Some(100),
            max_total_estimated_tokens: Some(300),
            min_context_epoch: Some(3),
            max_context_epoch: Some(1),
            expect_epoch_switch_reason: vec![EpochSwitchReason::DurableCompaction],
            require_s3_source: vec!["ext:missing".to_string()],
            max_unexpected_divergences: Some(0),
            min_s3_dropped_count: Some(5),
            min_s3_trimmed_count: Some(5),
            ..Expect::default()
        };
        let mut diverged_reports = reports.clone();
        diverged_reports[0].first_unexpected_divergence = Some(42);
        let failures = evaluate_context_report_assertions(&diverged_reports, &failing);
        for prefix in [
            "max_s3_tokens:",
            "max_total_estimated_tokens:",
            "min_context_epoch:",
            "max_context_epoch:",
            "expect_epoch_switch_reason:",
            "require_s3_source:",
            "max_unexpected_divergences:",
            "min_s3_dropped_count:",
            "min_s3_trimmed_count:",
        ] {
            assert!(
                failures.iter().any(|f| f.starts_with(prefix)),
                "missing failure {prefix:?} in {failures:?}"
            );
        }
    }
}
