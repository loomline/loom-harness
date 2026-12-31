use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEvent, CancellationToken, ContentBlock, ErrorDisposition, ErrorKind, ErrorPhase,
    ErrorVisibility, FailureOrigin, FailureRecord, LoomError, MAX_FAILURE_HINT_CHARS,
    MAX_FAILURE_MESSAGE_CHARS, Message, ModelEvent, ModelProvider, ModelRequest, ModelStream,
    OperationCommitPort, OperationIntentRecord, OperationOutcomeRecord, OperationOutcomeStatus,
    PermissionDecision, PermissionPolicy, PermissionRequest, SideEffectState, StopReason, Tool,
    ToolAnnotations, ToolContext, ToolFailure, ToolResult, Usage, normalize_request_messages,
    redact_text,
};

struct OneShotProvider {
    assistant: Message,
}

impl ModelProvider for OneShotProvider {
    fn name(&self) -> &str {
        "oneshot"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let has_tool_result = request.messages.iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        });
        let msg = if has_tool_result {
            let mut m = Message::assistant_text("done");
            m.stop_reason = Some(StopReason::EndTurn);
            m.usage = Some(Usage::default());
            m
        } else {
            self.assistant.clone()
        };
        futures::stream::iter(vec![ModelEvent::Message(msg)]).boxed()
    }
}

struct RecordingOutcomePort {
    outcomes: Mutex<Vec<OperationOutcomeRecord>>,
}

#[async_trait]
impl OperationCommitPort for RecordingOutcomePort {
    async fn commit_intents(&self, _intents: Vec<OperationIntentRecord>) -> Result<(), LoomError> {
        Ok(())
    }

    async fn commit_outcome(&self, outcome: OperationOutcomeRecord) -> Result<(), LoomError> {
        self.outcomes.lock().unwrap().push(outcome);
        Ok(())
    }
}

struct FixedTool {
    name: &'static str,
    read_only: bool,
    annotations: ToolAnnotations,
    outcome: ToolResult,
    sleep: Option<Duration>,
    timeout: Option<Duration>,
}

#[async_trait]
impl Tool for FixedTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "test tool"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn annotations(&self) -> ToolAnnotations {
        self.annotations.clone()
    }

    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        if let Some(d) = self.sleep {
            futures_timer::Delay::new(d).await;
        }
        self.outcome.clone()
    }
}

struct DenyAllPolicy;

impl PermissionPolicy for DenyAllPolicy {
    fn evaluate(&self, _request: &PermissionRequest) -> PermissionDecision {
        PermissionDecision::deny("blocked by policy")
    }
}

#[test]
fn new_error_kinds_and_phases_are_non_retryable_and_snake_case() {
    let kinds = [
        (ErrorKind::ToolUnavailable, "tool_unavailable"),
        (ErrorKind::CompactionThrashing, "compaction_thrashing"),
        (ErrorKind::PolicyUnavailable, "policy_unavailable"),
        (ErrorKind::ContentFiltered, "content_filtered"),
        (ErrorKind::ApprovalTimeout, "approval_timeout"),
        (ErrorKind::UserRejected, "user_rejected"),
        (ErrorKind::SuspensionExpired, "suspension_expired"),
        (ErrorKind::BudgetExhausted, "budget_exhausted"),
    ];
    for (kind, expected) in kinds {
        assert!(!kind.default_retryable(), "{kind:?} must not be retryable");
        assert_eq!(serde_json::to_value(kind).unwrap(), json!(expected));
    }
    assert_eq!(
        serde_json::to_value(ErrorPhase::Policy).unwrap(),
        json!("policy")
    );
    assert_eq!(
        serde_json::to_value(ErrorPhase::Budget).unwrap(),
        json!("budget")
    );
}

#[test]
fn loom_error_request_id_and_attempts_omit_when_absent_and_roundtrip() {
    let plain = LoomError::provider("boom");
    let plain_json = serde_json::to_value(&plain).unwrap();
    assert!(plain_json.get("request_id").is_none());
    assert!(plain_json.get("attempts").is_none());

    let enriched = plain.with_request_id("req_01abc").with_attempts(3);
    let json = serde_json::to_value(&enriched).unwrap();
    assert_eq!(json["request_id"], "req_01abc");
    assert_eq!(json["attempts"], 3);
    let decoded: LoomError = serde_json::from_value(json).unwrap();
    assert_eq!(decoded, enriched);
}

#[test]
fn redact_text_scrubs_url_userinfo_and_token_prefixes_without_touching_paths() {
    let input = concat!(
        "failed https://admin:supersecret@db.internal:5432/app ",
        "ok https://example.com/@alice/profile ",
        "aws=AKIAIOSFODNN7EXAMPLE ",
        "gcp=AIzaSyA1234567890abcdef ",
        "gl=glpat-1234567890abcdef ",
        "gh=ghs_1234567890abcdef ",
        "sl=xoxs-1234567890abcdef"
    );
    let redacted = redact_text(input);
    for secret in [
        "supersecret",
        "AKIAIOSFODNN7EXAMPLE",
        "AIzaSyA1234567890abcdef",
        "glpat-1234567890abcdef",
        "ghs_1234567890abcdef",
        "xoxs-1234567890abcdef",
    ] {
        assert!(!redacted.contains(secret), "leaked {secret}: {redacted}");
    }
    assert!(
        redacted.contains("https://[REDACTED]@db.internal:5432/app"),
        "{redacted}"
    );
    assert!(
        redacted.contains("https://example.com/@alice/profile"),
        "{redacted}"
    );
}

#[test]
fn redact_text_handles_escaped_json_quotes_case_insensitive_schemes_and_extra_keys() {
    for key in [
        "api_token",
        "security_token",
        "github_token",
        "session_token",
        "id_token",
        "cookie",
        "x_api_token",
        "aws_security_token",
        "set-cookie",
    ] {
        assert!(
            loom_core::observability::is_sensitive_key(key),
            "expected sensitive key: {key}"
        );
    }

    let escaped =
        r#"{\"api_key\":\"esc-secret-123\",\"session_token\":\"tok-456\",\"safe\":\"ok\"}"#;
    let redacted_escaped = redact_text(escaped);
    assert!(
        !redacted_escaped.contains("esc-secret-123"),
        "{redacted_escaped}"
    );
    assert!(!redacted_escaped.contains("tok-456"), "{redacted_escaped}");
    assert!(
        redacted_escaped.contains(r#"\"safe\":\"ok\""#),
        "{redacted_escaped}"
    );
    assert!(
        redacted_escaped.contains(r#"\"api_key\":\"[REDACTED]\""#),
        "{redacted_escaped}"
    );
    assert!(
        redacted_escaped.contains(r#"\"session_token\":\"[REDACTED]\""#),
        "{redacted_escaped}"
    );

    let schemes = "BEARER top_secret_bearer basic dXNlcjpwYXNz BASIC cGFzc3dvcmQ=";
    let redacted_schemes = redact_text(schemes);
    assert!(
        !redacted_schemes.contains("top_secret_bearer"),
        "{redacted_schemes}"
    );
    assert!(
        !redacted_schemes.contains("dXNlcjpwYXNz"),
        "{redacted_schemes}"
    );
    assert!(
        !redacted_schemes.contains("cGFzc3dvcmQ="),
        "{redacted_schemes}"
    );
    assert!(
        redacted_schemes.contains("BEARER [REDACTED]"),
        "{redacted_schemes}"
    );
    assert!(
        redacted_schemes.contains("basic [REDACTED]"),
        "{redacted_schemes}"
    );
    assert!(
        redacted_schemes.contains("BASIC [REDACTED]"),
        "{redacted_schemes}"
    );
}

#[test]
fn failure_record_redacts_before_truncating_message_and_hint() {
    let msg = format!(
        "{} AKIAIOSFODNN7EXAMPLE {}",
        "a".repeat(995),
        "z".repeat(100)
    );
    let hint = format!(
        "{} glpat-1234567890abcdef {}",
        "h".repeat(230),
        "y".repeat(50)
    );
    let error = LoomError::new(ErrorKind::Upstream, msg)
        .with_phase(ErrorPhase::Stream)
        .with_provider_code("overloaded")
        .with_request_id("req_xyz")
        .with_attempts(2)
        .with_details(json!({
            "http_status": 529,
            "code": "upstream_busy",
            "hint": hint,
        }));
    let record = FailureRecord::from_error(
        &error,
        FailureOrigin::Provider,
        ErrorDisposition::AbortTurn,
        SideEffectState::None,
        ErrorVisibility::Both,
    );
    assert!(record.message.chars().count() <= MAX_FAILURE_MESSAGE_CHARS);
    assert!(record.hint.as_deref().unwrap().chars().count() <= MAX_FAILURE_HINT_CHARS);
    assert!(!record.message.contains("AKIA"));
    assert!(!record.hint.as_deref().unwrap().contains("glpat-"));
    assert_eq!(record.http_status, Some(529));
    assert_eq!(record.code.as_deref(), Some("upstream_busy"));
    assert_eq!(record.provider_code.as_deref(), Some("overloaded"));
    assert_eq!(record.request_id.as_deref(), Some("req_xyz"));
    assert_eq!(record.attempts, 2);
}

#[test]
fn tool_result_synthetic_and_failure_serde_and_conversion_preserve_fields() {
    let ok = ToolResult::text("hi");
    let ok_json = serde_json::to_value(&ok).unwrap();
    assert!(ok_json.get("synthetic").is_none());
    assert!(ok_json.get("failure").is_none());

    let synth = ToolResult::synthetic_error_kind(ErrorKind::Cancelled, "cancelled")
        .with_origin(FailureOrigin::Harness)
        .with_side_effect(SideEffectState::Unknown)
        .with_hint("check state");
    let block = ContentBlock::from_tool_result("c1", Some("write".into()), &synth);
    let block_json = serde_json::to_value(&block).unwrap();
    assert_eq!(block_json["synthetic"], true);
    assert_eq!(block_json["failure"]["origin"], "harness");
    assert_eq!(block_json["failure"]["side_effect"], "unknown");
    assert_eq!(block_json["failure"]["hint"], "check state");
    let back: ContentBlock = serde_json::from_value(block_json).unwrap();
    assert_eq!(back, block);
}

#[test]
fn conservative_side_effect_derivation_and_denied_outcome_mapping() {
    let run_case = |tool: Arc<dyn Tool>,
                    policy: Option<Arc<dyn PermissionPolicy>>,
                    stop_reason: StopReason| {
        let mut assistant =
            Message::assistant(vec![ContentBlock::tool_call("c1", tool.name(), json!({}))]);
        assistant.stop_reason = Some(stop_reason);
        assistant.usage = Some(Usage::default());
        let port = Arc::new(RecordingOutcomePort {
            outcomes: Mutex::new(Vec::new()),
        });
        let mut builder = Agent::builder(Arc::new(OneShotProvider { assistant }), "m")
            .tool(tool)
            .operation_commit_port(port.clone());
        if let Some(policy) = policy {
            builder = builder.permission_policy(policy);
        }
        let agent = builder.build();
        let mut tool_end = None;
        block_on(async {
            let (mut run, _) = agent.start(vec![], "go", CancellationToken::new()).unwrap();
            while let Some(ev) = run.next().await {
                if let AgentEvent::ToolExecutionEnd { result, .. } = ev {
                    tool_end = Some(result);
                }
            }
        });
        (
            tool_end.expect("tool execution end"),
            port.outcomes.lock().unwrap().clone(),
        )
    };

    // 1. Strictly read-only body failure -> SideEffectState::None.
    let (ro_res, _) = run_case(
        Arc::new(FixedTool {
            name: "read_only",
            read_only: true,
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                ..Default::default()
            },
            outcome: ToolResult::error("missing file"),
            sleep: None,
            timeout: None,
        }),
        None,
        StopReason::ToolUse,
    );
    assert!(!ro_res.synthetic);
    assert_eq!(ro_res.failure.unwrap().side_effect, SideEffectState::None);

    // 2. Read-only flag with destructive_hint -> SideEffectState::Unknown.
    let (destr_res, _) = run_case(
        Arc::new(FixedTool {
            name: "ro_destructive",
            read_only: true,
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: true,
                ..Default::default()
            },
            outcome: ToolResult::error("boom"),
            sleep: None,
            timeout: None,
        }),
        None,
        StopReason::ToolUse,
    );
    let destr_failure = destr_res.failure.unwrap();
    assert_eq!(destr_failure.side_effect, SideEffectState::Unknown);
    assert!(destr_failure.hint.is_some());

    // 3. Non-read-only timeout -> SideEffectState::Unknown.
    let (timeout_res, timeout_outcomes) = run_case(
        Arc::new(FixedTool {
            name: "mutator",
            read_only: false,
            annotations: ToolAnnotations::default(),
            outcome: ToolResult::text("late"),
            sleep: Some(Duration::from_millis(80)),
            timeout: Some(Duration::from_millis(10)),
        }),
        None,
        StopReason::ToolUse,
    );
    assert_eq!(
        timeout_res.failure.unwrap().side_effect,
        SideEffectState::Unknown
    );
    assert_eq!(timeout_outcomes[0].status, OperationOutcomeStatus::TimedOut);

    // 4. Preflight permission deny -> NotStarted + OperationOutcomeStatus::Denied.
    let (perm_res, perm_outcomes) = run_case(
        Arc::new(FixedTool {
            name: "mutator",
            read_only: false,
            annotations: ToolAnnotations::default(),
            outcome: ToolResult::text("never"),
            sleep: None,
            timeout: None,
        }),
        Some(Arc::new(DenyAllPolicy)),
        StopReason::ToolUse,
    );
    assert_eq!(
        perm_res.failure.unwrap().side_effect,
        SideEffectState::NotStarted
    );
    assert_eq!(perm_outcomes[0].status, OperationOutcomeStatus::Denied);

    // 5. MaxTokens -> synthetic=true + NotStarted + Provider origin.
    let (max_res, _) = run_case(
        Arc::new(FixedTool {
            name: "mutator",
            read_only: false,
            annotations: ToolAnnotations::default(),
            outcome: ToolResult::text("never"),
            sleep: None,
            timeout: None,
        }),
        None,
        StopReason::MaxTokens,
    );
    assert!(max_res.synthetic);
    let max_failure = max_res.failure.unwrap();
    assert_eq!(max_failure.origin, FailureOrigin::Provider);
    assert_eq!(max_failure.side_effect, SideEffectState::NotStarted);

    // 6. Denial error kinds returned from tool execution map to Denied.
    for kind in [
        ErrorKind::PolicyUnavailable,
        ErrorKind::ToolUnavailable,
        ErrorKind::ApprovalTimeout,
        ErrorKind::UserRejected,
        ErrorKind::SuspensionExpired,
    ] {
        let (_, outcomes) = run_case(
            Arc::new(FixedTool {
                name: "policy_tool",
                read_only: false,
                annotations: ToolAnnotations::default(),
                outcome: ToolResult::error_kind(kind, "denied"),
                sleep: None,
                timeout: None,
            }),
            None,
            StopReason::ToolUse,
        );
        assert_eq!(
            outcomes[0].status,
            OperationOutcomeStatus::Denied,
            "expected Denied for {kind:?}"
        );
    }
}

#[test]
fn normalize_preserves_failure_and_synthesizes_interrupted_failure() {
    let existing_failure = ToolFailure::new(
        FailureOrigin::Tool,
        ErrorKind::ToolError,
        false,
        SideEffectState::Unknown,
    )
    .with_hint("check file");
    let real = ContentBlock::from_tool_result(
        "c1",
        Some("write".into()),
        &ToolResult::error("disk full").with_failure(existing_failure.clone()),
    );
    let mut messages = vec![
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "write", json!({})),
            ContentBlock::tool_call("c2", "write", json!({})),
        ]),
        Message::tool_results(vec![real]),
    ];
    normalize_request_messages(&mut messages);
    assert_eq!(messages.len(), 2);
    let ContentBlock::ToolResult {
        synthetic: s1,
        failure: f1,
        ..
    } = &messages[1].content[0]
    else {
        panic!("expected ToolResult for c1");
    };
    assert!(!s1);
    assert_eq!(f1.as_ref(), Some(&existing_failure));

    let ContentBlock::ToolResult {
        synthetic: s2,
        failure: f2,
        ..
    } = &messages[1].content[1]
    else {
        panic!("expected ToolResult for c2");
    };
    assert!(*s2);
    assert_eq!(
        f2.as_ref().map(|f| f.side_effect),
        Some(SideEffectState::Unknown)
    );
}
