use serde_json::json;

use loom_core::{ContentBlock, ErrorInfo, ErrorKind, ErrorPhase, LoomError, ToolResult};

#[test]
fn error_kind_and_phase_serialize_snake_case() {
    let kinds = [
        (ErrorKind::Auth, "auth"),
        (ErrorKind::Permission, "permission"),
        (ErrorKind::InvalidRequest, "invalid_request"),
        (ErrorKind::NotFound, "not_found"),
        (ErrorKind::RateLimit, "rate_limit"),
        (ErrorKind::QuotaExhausted, "quota_exhausted"),
        (ErrorKind::Upstream, "upstream"),
        (ErrorKind::Network, "network"),
        (ErrorKind::Timeout, "timeout"),
        (ErrorKind::ContextOverflow, "context_overflow"),
        (ErrorKind::UnsupportedMedia, "unsupported_media"),
        (ErrorKind::ToolError, "tool_error"),
        (ErrorKind::ToolTimeout, "tool_timeout"),
        (ErrorKind::Cancelled, "cancelled"),
        (ErrorKind::Conflict, "conflict"),
        (ErrorKind::Config, "config"),
        (ErrorKind::Session, "session"),
        (ErrorKind::Internal, "internal"),
    ];
    for (kind, expected) in kinds {
        let value = serde_json::to_value(kind).unwrap();
        assert_eq!(value, json!(expected));
        let back: ErrorKind = serde_json::from_value(value).unwrap();
        assert_eq!(back, kind);
    }

    let phases = [
        (ErrorPhase::Setup, "setup"),
        (ErrorPhase::Transport, "transport"),
        (ErrorPhase::Stream, "stream"),
        (ErrorPhase::Tool, "tool"),
        (ErrorPhase::Hook, "hook"),
        (ErrorPhase::Middleware, "middleware"),
        (ErrorPhase::Compaction, "compaction"),
        (ErrorPhase::Session, "session"),
        (ErrorPhase::Protocol, "protocol"),
        (ErrorPhase::Unknown, "unknown"),
    ];
    for (phase, expected) in phases {
        let value = serde_json::to_value(phase).unwrap();
        assert_eq!(value, json!(expected));
        let back: ErrorPhase = serde_json::from_value(value).unwrap();
        assert_eq!(back, phase);
    }
}

#[test]
fn retryable_defaults_follow_error_kind() {
    let retryable = [
        ErrorKind::RateLimit,
        ErrorKind::Upstream,
        ErrorKind::Network,
        ErrorKind::Timeout,
    ];
    for kind in [
        ErrorKind::Auth,
        ErrorKind::Permission,
        ErrorKind::InvalidRequest,
        ErrorKind::NotFound,
        ErrorKind::RateLimit,
        ErrorKind::QuotaExhausted,
        ErrorKind::Upstream,
        ErrorKind::Network,
        ErrorKind::Timeout,
        ErrorKind::ContextOverflow,
        ErrorKind::UnsupportedMedia,
        ErrorKind::ToolError,
        ErrorKind::ToolTimeout,
        ErrorKind::Cancelled,
        ErrorKind::Conflict,
        ErrorKind::Config,
        ErrorKind::Session,
        ErrorKind::Internal,
    ] {
        let expected = retryable.contains(&kind);
        assert_eq!(kind.default_retryable(), expected, "{kind:?}");
        let err = LoomError::new(kind, "boom");
        assert_eq!(err.retryable, expected, "{kind:?}");
        assert_eq!(err.message, "boom");
        assert_eq!(err.to_string(), "boom");
    }

    let err = LoomError::provider("x").with_retryable(false);
    assert!(!err.retryable);
    let err = LoomError::tool("x").with_retryable(true);
    assert!(err.retryable);
}

#[test]
fn constructors_and_builders_set_fields() {
    let cases = [
        (LoomError::provider("p"), ErrorKind::Upstream),
        (LoomError::tool("t"), ErrorKind::ToolError),
        (LoomError::session("s"), ErrorKind::Session),
        (LoomError::config("c"), ErrorKind::Config),
        (LoomError::context_overflow("o"), ErrorKind::ContextOverflow),
    ];
    for (err, kind) in cases {
        assert_eq!(err.kind, kind);
        assert_eq!(err.phase, None);
    }
    let cancel = LoomError::cancel();
    assert_eq!(cancel.kind, ErrorKind::Cancelled);
    assert_eq!(cancel.message, "cancelled");
    assert!(!cancel.retryable);

    for (err, kind, code) in [
        (
            LoomError::state_conflict("dup"),
            ErrorKind::Conflict,
            "state_conflict",
        ),
        (
            LoomError::context_lease_expired("expired"),
            ErrorKind::Permission,
            "context_lease_expired",
        ),
        (
            LoomError::deadline_exceeded("late"),
            ErrorKind::Timeout,
            "deadline_exceeded",
        ),
        (
            LoomError::session_active("busy"),
            ErrorKind::Conflict,
            "session_active",
        ),
        (
            LoomError::writer_fenced("stale epoch"),
            ErrorKind::Conflict,
            "writer_fenced",
        ),
        (
            LoomError::stale_revision("old rev"),
            ErrorKind::Conflict,
            "stale_revision",
        ),
    ] {
        assert_eq!(err.kind, kind);
        assert!(!err.retryable);
        assert_eq!(err.details, Some(json!({ "code": code })));
    }

    let err = LoomError::provider("rate limited")
        .with_retry_after_ms(1500)
        .with_provider_code("rate_limit_error")
        .with_phase(ErrorPhase::Transport)
        .with_details(json!({"request_id": "req_1"}))
        .with_retryable(true);
    assert_eq!(err.retry_after_ms, Some(1500));
    assert_eq!(err.provider_code.as_deref(), Some("rate_limit_error"));
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
    assert_eq!(err.details, Some(json!({"request_id": "req_1"})));
    assert!(err.retryable);

    // The alias is interchangeable with the struct.
    fn takes_info(info: ErrorInfo) -> LoomError {
        info
    }
    assert_eq!(takes_info(err.clone()), err);
}

#[test]
fn optional_error_fields_are_omitted_and_roundtrip() {
    let minimal = LoomError::config("bad config");
    let value = serde_json::to_value(&minimal).unwrap();
    assert_eq!(
        value,
        json!({"kind": "config", "message": "bad config", "retryable": false})
    );
    assert!(value.get("retry_after_ms").is_none());
    assert!(value.get("details").is_none());
    assert!(value.get("provider_code").is_none());
    assert!(value.get("phase").is_none());
    assert!(value.get("details").is_none());
    let back: LoomError = serde_json::from_value(value).unwrap();
    assert_eq!(back, minimal);

    let full = LoomError::new(ErrorKind::RateLimit, "slow down")
        .with_retry_after_ms(250)
        .with_provider_code("rl")
        .with_phase(ErrorPhase::Protocol)
        .with_details(json!({"k": 1}));
    let round_trip: LoomError =
        serde_json::from_value(serde_json::to_value(&full).unwrap()).unwrap();
    assert_eq!(round_trip, full);

    // Legacy/shallow payloads without retryable default to false.
    let partial: LoomError =
        serde_json::from_value(json!({"kind": "upstream", "message": "x"})).unwrap();
    assert!(!partial.retryable);
}

#[test]
fn context_overflow_heuristic_matches_kinds_and_indicators() {
    assert!(LoomError::context_overflow("anything").is_context_overflow());
    // Heuristic applies only to provider-ish kinds.
    for kind in [
        ErrorKind::Upstream,
        ErrorKind::InvalidRequest,
        ErrorKind::Internal,
    ] {
        assert!(LoomError::new(kind, "prompt is too long").is_context_overflow());
        assert!(!LoomError::new(kind, "unauthorized").is_context_overflow());
    }
    for message in [
        "error code context_length_exceeded",
        "Context Length Exceeded",
        "maximum context length is 200000 tokens",
        "exceeded your CONTEXT WINDOW",
        "Too many tokens in request",
        "prompt is too long: 250000 tokens",
        "input length and `max_tokens` exceed context limit",
        "Request too large for model",
        "request_too_large: Request exceeds the maximum size",
        "Please reduce the length of the messages or completion",
        "This model's maximum prompt length is 131072 but input has more",
        "decoded body exceeds 50331648 bytes",
    ] {
        assert!(
            LoomError::provider(message).is_context_overflow(),
            "expected overflow: {message}"
        );
    }
    for kind in [
        ErrorKind::Auth,
        ErrorKind::Permission,
        ErrorKind::RateLimit,
        ErrorKind::QuotaExhausted,
        ErrorKind::Timeout,
        ErrorKind::ToolError,
        ErrorKind::Cancelled,
        ErrorKind::Conflict,
        ErrorKind::Config,
        ErrorKind::Session,
    ] {
        assert!(
            !LoomError::new(kind, "context window").is_context_overflow(),
            "kind {kind:?} should not be classified as overflow"
        );
    }
}

#[test]
fn tool_result_error_field_behavior() {
    let ok = ToolResult::text("fine");
    assert!(!ok.is_error);
    assert!(ok.error.is_none());
    let value = serde_json::to_value(&ok).unwrap();
    assert!(value.get("error").is_none());
    assert_eq!(value["content"][0]["text"], "fine");

    let err = ToolResult::error("bad");
    assert!(err.is_error);
    let stored = err.error.clone().unwrap();
    assert_eq!(stored.kind, ErrorKind::ToolError);
    assert_eq!(stored.message, "bad");
    assert_eq!(err.error_kind_of(), Some(ErrorKind::ToolError));

    let timeout = ToolResult::error_kind(ErrorKind::ToolTimeout, "tool timed out after 1s");
    assert!(timeout.is_error);
    assert_eq!(timeout.error_kind_of(), Some(ErrorKind::ToolTimeout));
    assert_eq!(
        timeout.content,
        vec![ContentBlock::text("tool timed out after 1s")]
    );

    let custom = LoomError::new(ErrorKind::Permission, "nope").with_phase(ErrorPhase::Tool);
    let with = ToolResult::with_error(custom.clone(), "tool call denied: nope");
    assert!(with.is_error);
    assert_eq!(with.error, Some(custom));
    assert_eq!(
        with.content,
        vec![ContentBlock::text("tool call denied: nope")]
    );

    // Roundtrip with and without error; old JSON lacking the field still loads.
    let round_trip: ToolResult =
        serde_json::from_value(serde_json::to_value(&timeout).unwrap()).unwrap();
    assert_eq!(round_trip, timeout);
    let legacy: ToolResult = serde_json::from_value(json!({
        "content": [{"type": "text", "text": "old"}],
        "is_error": true
    }))
    .unwrap();
    assert!(legacy.is_error);
    assert!(legacy.error.is_none());
}
