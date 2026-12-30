use std::sync::Arc;

use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, MediaKind, MediaSource, Message, ModelEvent,
    ModelParams, StopReason, ThinkingConfig, ToolChoice, Usage,
};
use loom_runtime::{ProviderSummarizer, render_transcript};
use loom_session::Summarizer;
use loom_subagent::{RolloutBudget, RolloutBudgetConfig};
use loom_testing::ScriptedProvider;
use serde_json::json;

fn assistant_message(content: Vec<ContentBlock>, stop_reason: Option<StopReason>) -> Message {
    let mut message = Message::assistant(content);
    message.stop_reason = stop_reason;
    message
}

fn response_provider(
    content: Vec<ContentBlock>,
    stop_reason: Option<StopReason>,
    usage: Option<Usage>,
) -> Arc<ScriptedProvider> {
    let mut message = assistant_message(content, stop_reason);
    message.usage = usage;
    Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        message,
    )]]))
}

#[tokio::test]
async fn summarizer_builds_plain_text_request_and_returns_summary() {
    let usage = Usage {
        input_tokens: 10,
        output_tokens: 5,
        ..Default::default()
    };
    let provider = response_provider(
        vec![ContentBlock::text("the summary")],
        Some(StopReason::EndTurn),
        Some(usage),
    );
    let params = ModelParams {
        max_tokens: Some(500),
        temperature: Some(0.3),
        thinking: Some(ThinkingConfig {
            enabled: true,
            budget_tokens: Some(100),
        }),
        response_schema: Some(json!({"type": "object"})),
        top_p: Some(0.8),
        stop: Some(vec!["STOP".into()]),
        tool_choice: Some(ToolChoice::Auto),
        extra: Some([("seed".to_string(), json!(1))].into_iter().collect()),
    };
    let summarizer = ProviderSummarizer::new(provider.clone(), "summarizer-model", params);

    let messages = vec![
        Message::user("hello"),
        Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "hidden".into(),
                signature: None,
            },
            ContentBlock::text("visible"),
        ]),
    ];
    let text = summarizer.summarize(&messages).await.unwrap();
    assert_eq!(text, "the summary");

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.model, "summarizer-model");
    assert!(request.tools.is_empty());
    let system = request.system.as_deref().unwrap();
    assert!(system.contains("summarize conversations"));
    assert_eq!(request.messages.len(), 1);
    let prompt = join_text(&request.messages[0]);
    assert!(prompt.contains("[user]\nhello"));
    assert!(prompt.contains("[assistant]\nvisible"));
    assert!(!prompt.contains("hidden"));
    assert_eq!(request.params.max_tokens, Some(500));
    assert_eq!(request.params.temperature, Some(0.3));
    assert_eq!(request.params.top_p, Some(0.8));
    assert_eq!(
        request.params.thinking.as_ref().unwrap().budget_tokens,
        Some(100)
    );
    assert!(request.params.response_schema.is_none());
    assert!(request.params.stop.is_none());
    assert!(request.params.tool_choice.is_none());
    assert!(request.params.extra.is_none());
}

fn join_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn summarizer_appends_instructions_and_turn_prefix_prompt() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(assistant_message(
            vec![ContentBlock::text("first")],
            Some(StopReason::EndTurn),
        ))],
        vec![ModelEvent::Message(assistant_message(
            vec![ContentBlock::text("second")],
            Some(StopReason::EndTurn),
        ))],
        vec![ModelEvent::Message(assistant_message(
            vec![ContentBlock::text("third")],
            Some(StopReason::EndTurn),
        ))],
    ]));
    let summarizer = ProviderSummarizer::new(provider.clone(), "m", ModelParams::default());
    let cancel = CancellationToken::new();
    let messages = vec![Message::user("hi")];

    let text = summarizer
        .summarize_with_instructions_and_cancel(&messages, Some("  focus here  "), &cancel)
        .await
        .unwrap();
    assert_eq!(text, "first");
    let text = summarizer
        .summarize_with_instructions_and_cancel(&messages, Some("   "), &cancel)
        .await
        .unwrap();
    assert_eq!(text, "second");
    let text = summarizer
        .summarize_turn_prefix_with_cancel(&messages, Some("extra"), &cancel)
        .await
        .unwrap();
    assert_eq!(text, "third");

    let requests = provider.requests();
    assert!(
        requests[0]
            .system
            .as_deref()
            .unwrap()
            .ends_with("\n\nfocus here")
    );
    assert!(
        !requests[1]
            .system
            .as_deref()
            .unwrap()
            .contains("focus here")
    );
    let prefix = requests[2].system.as_deref().unwrap();
    assert!(prefix.contains("earlier context"));
    assert!(prefix.ends_with("\n\nextra"));
}

#[tokio::test]
async fn summarizer_charges_shared_budget() {
    let usage = Usage {
        input_tokens: 100,
        output_tokens: 50,
        ..Default::default()
    };
    let provider = response_provider(
        vec![ContentBlock::text("ok")],
        Some(StopReason::EndTurn),
        Some(usage),
    );
    let budget = RolloutBudget::new(RolloutBudgetConfig {
        limit_tokens: 10_000,
        enforce_limit: true,
        reminder_at_remaining_tokens: Vec::new(),
        sampling_token_weight: 1.0,
        prefill_token_weight: 1.0,
    })
    .unwrap();
    let summarizer = ProviderSummarizer::new(provider, "m", ModelParams::default())
        .with_budget(Some(budget.clone()));
    summarizer.summarize(&[Message::user("hi")]).await.unwrap();
    assert!(budget.used_weighted_tokens() > 0.0);
}

#[tokio::test]
async fn summarizer_fails_closed_on_cancellation_and_bad_responses() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let summarizer = ProviderSummarizer::new(provider.clone(), "m", ModelParams::default());
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = summarizer
        .summarize_with_cancel(&[Message::user("hi")], &cancelled)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert!(provider.requests().is_empty());

    let provider = response_provider(
        vec![ContentBlock::text("partial")],
        Some(StopReason::MaxTokens),
        None,
    );
    let summarizer = ProviderSummarizer::new(provider, "m", ModelParams::default());
    let error = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert!(error.message.contains("truncated"));

    let provider = response_provider(
        vec![ContentBlock::ToolCall {
            id: "1".into(),
            name: "tool".into(),
            arguments: json!({}),
            arguments_error: None,
        }],
        Some(StopReason::ToolUse),
        None,
    );
    let summarizer = ProviderSummarizer::new(provider, "m", ModelParams::default());
    let error = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert!(error.message.contains("tool call"));

    let provider = response_provider(vec![ContentBlock::text("  ")], None, None);
    let summarizer = ProviderSummarizer::new(provider, "m", ModelParams::default());
    let error = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert!(error.message.contains("no text"));

    let no_retry = loom_core::RetryConfig::new(
        0,
        std::time::Duration::from_millis(1),
        std::time::Duration::from_millis(1),
    )
    .with_jitter(false);
    let provider = Arc::new(ScriptedProvider::new(vec![vec![]]));
    let summarizer =
        ProviderSummarizer::new(provider, "m", ModelParams::default()).with_retry(no_retry.clone());
    let error = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert!(error.message.contains("without a message"));

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        loom_core::LoomError::provider("upstream failed"),
    )]]));
    let summarizer =
        ProviderSummarizer::new(provider, "m", ModelParams::default()).with_retry(no_retry);
    let error = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert!(error.message.contains("upstream failed"));

    let provider = response_provider(
        vec![ContentBlock::text("x")],
        Some(StopReason::Cancelled),
        None,
    );
    let summarizer = ProviderSummarizer::new(provider, "m", ModelParams::default());
    let error = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);

    let provider = response_provider(vec![ContentBlock::text("x")], Some(StopReason::Error), None);
    let summarizer = ProviderSummarizer::new(provider, "m", ModelParams::default());
    let error = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert!(error.message.contains("error"));
}

#[test]
fn render_transcript_formats_blocks_and_truncates_tool_results() {
    let long = "a".repeat(2_500);
    let tool_result = ContentBlock::ToolResult {
        tool_call_id: "call-1".into(),
        tool_name: Some("bash".into()),
        content: vec![ContentBlock::text(long)],
        is_error: false,
        synthetic: false,
        failure: None,
    };
    let media = ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".into(),
        source: MediaSource::Url {
            url: "http://example.invalid/image.png".into(),
        },
        name: None,
    };
    let messages = vec![
        Message::user("question"),
        Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "secret".into(),
                signature: None,
            },
            ContentBlock::text("answer"),
            ContentBlock::ToolCall {
                id: "call-1".into(),
                name: "bash".into(),
                arguments: json!({"command": "echo hi"}),
                arguments_error: None,
            },
        ]),
        Message::tool_results(vec![tool_result, media]),
        Message::new(
            loom_core::Role::User,
            vec![ContentBlock::Hint { hint: "tip".into() }],
        ),
    ];
    let transcript = render_transcript(&messages);
    assert!(transcript.contains("[user]\nquestion"));
    assert!(transcript.contains("[assistant]\nanswer"));
    assert!(!transcript.contains("secret"));
    assert!(transcript.contains("tool_call bash(call-1):"));
    assert!(transcript.contains("echo hi"));
    assert!(transcript.contains("tool_result call-1: "));
    assert!(transcript.contains("[... 500 more characters truncated]"));
    assert!(transcript.contains("[image]"));
    assert!(transcript.contains("[hint] tip"));

    let error_result = ContentBlock::ToolResult {
        tool_call_id: "call-2".into(),
        tool_name: None,
        content: vec![ContentBlock::text("boom")],
        is_error: true,
        synthetic: false,
        failure: None,
    };
    let rendered = render_transcript(&[Message::tool_results(vec![error_result])]);
    assert!(rendered.contains("tool_result call-2 [error]: boom"));
}

#[tokio::test]
async fn summarizer_prompts_include_failed_approaches_and_recovery_handles_sections() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(assistant_message(
            vec![ContentBlock::text("summary 1")],
            Some(StopReason::EndTurn),
        ))],
        vec![ModelEvent::Message(assistant_message(
            vec![ContentBlock::text("summary 2")],
            Some(StopReason::EndTurn),
        ))],
    ]));
    let summarizer = ProviderSummarizer::new(provider.clone(), "m", ModelParams::default());
    let cancel = CancellationToken::new();
    let messages = vec![Message::user("work")];

    summarizer.summarize(&messages).await.unwrap();
    summarizer
        .summarize_turn_prefix_with_cancel(&messages, None, &cancel)
        .await
        .unwrap();

    let requests = provider.requests();
    let main_sys = requests[0].system.as_deref().unwrap();
    assert!(main_sys.contains("## Failed Approaches & Error Evidence"));
    assert!(main_sys.contains("## Recovery Handles"));

    let prefix_sys = requests[1].system.as_deref().unwrap();
    assert!(prefix_sys.contains("## Failed Approaches & Error Evidence"));
    assert!(prefix_sys.contains("## Recovery Handles"));
}

#[test]
fn render_transcript_preserves_error_tails_handles_and_media_artifact_refs() {
    let blob_id = "a".repeat(64);
    let media_blob_id = "b".repeat(64);
    let top_media_blob_id = "c".repeat(64);

    // Oversized error tool result (> 2,000 chars): trailing root cause + mid-text handles survive.
    let error_output = format!(
        "prefix noise\n{}\nsee entry:e-42 and blob:{blob_id}\n{}\nROOT_CAUSE_PANIC: assertion failed at src/main.rs:99",
        "verbose log line\n".repeat(120),
        "more stack noise\n".repeat(120),
    );
    let error_result = ContentBlock::ToolResult {
        tool_call_id: "call-err".into(),
        tool_name: Some("cmd".into()),
        content: vec![ContentBlock::text(error_output)],
        is_error: true,
        synthetic: false,
        failure: None,
    };

    // Oversized normal tool result (> 2,000 chars) with head, tail, middle handle, and nested media ref.
    let normal_output = format!(
        "NORMAL_HEAD_MARKER\n{}\nmid handle blob:{blob_id}\n{}\nNORMAL_TAIL_MARKER",
        "x".repeat(1_600),
        "y".repeat(1_600),
    );
    let nested_media = ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".into(),
        source: MediaSource::Artifact(loom_core::ArtifactRef {
            id: media_blob_id.clone(),
            location: "blobs/b".into(),
            bytes: 128,
            sha256: Some(media_blob_id.clone()),
        }),
        name: Some("shot.png".into()),
    };
    let normal_result = ContentBlock::ToolResult {
        tool_call_id: "call-ok".into(),
        tool_name: Some("reader".into()),
        content: vec![ContentBlock::text(normal_output), nested_media],
        is_error: false,
        synthetic: false,
        failure: None,
    };

    let top_media = ContentBlock::Media {
        kind: MediaKind::File,
        media_type: "application/pdf".into(),
        source: MediaSource::Artifact(loom_core::ArtifactRef {
            id: top_media_blob_id.clone(),
            location: "blobs/c".into(),
            bytes: 256,
            sha256: Some(top_media_blob_id.clone()),
        }),
        name: Some("report.pdf".into()),
    };

    let rendered = render_transcript(&[
        Message::tool_results(vec![error_result, normal_result]),
        Message::new(loom_core::Role::User, vec![top_media]),
    ]);

    assert!(
        rendered.contains("ROOT_CAUSE_PANIC: assertion failed at src/main.rs:99"),
        "error tail must be preserved: {rendered}"
    );
    assert!(
        rendered.contains(&format!("blob:{blob_id}")),
        "blob handle must be preserved: {rendered}"
    );
    assert!(
        rendered.contains("entry:e-42"),
        "entry handle must be preserved: {rendered}"
    );
    assert!(
        rendered.contains("NORMAL_HEAD_MARKER") && rendered.contains("NORMAL_TAIL_MARKER"),
        "normal tool result must preserve head + tail: {rendered}"
    );
    assert!(
        rendered.contains(&format!("[image blob:{media_blob_id}]")),
        "nested media artifact ref must be preserved: {rendered}"
    );
    assert!(
        rendered.contains(&format!("[file blob:{top_media_blob_id}]")),
        "top-level media artifact ref must be preserved: {rendered}"
    );
}

#[tokio::test]
async fn summarizer_retries_transient_errors_and_attaches_compaction_error_on_exhaustion() {
    use loom_core::{LoomError, RetryConfig};
    use std::time::Duration;

    let transient = LoomError::new(ErrorKind::RateLimit, "rate limited").with_retryable(true);
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(transient.clone())],
        vec![ModelEvent::Message(assistant_message(
            vec![ContentBlock::text("recovered summary")],
            Some(StopReason::EndTurn),
        ))],
    ]));
    let retry =
        RetryConfig::new(2, Duration::from_millis(1), Duration::from_millis(5)).with_jitter(false);
    let summarizer = ProviderSummarizer::new(provider.clone(), "m", ModelParams::default())
        .with_retry(retry.clone());
    let summary = summarizer
        .summarize_with_cancel(&[Message::user("hello")], &CancellationToken::new())
        .await
        .expect("should recover on retry");
    assert_eq!(summary, "recovered summary");
    assert_eq!(provider.requests().len(), 2);

    // Exhaustion attaches details.compaction_error with attempt count.
    let failing = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(
            LoomError::new(ErrorKind::Upstream, "boom 1").with_retryable(true),
        )],
        vec![ModelEvent::Error(
            LoomError::new(ErrorKind::Upstream, "boom 2").with_retryable(true),
        )],
    ]));
    let summarizer = ProviderSummarizer::new(failing.clone(), "m", ModelParams::default())
        .with_retry(
            RetryConfig::new(1, Duration::from_millis(1), Duration::from_millis(5))
                .with_jitter(false),
        );
    let err = summarizer
        .summarize_with_cancel(&[Message::user("hello")], &CancellationToken::new())
        .await
        .expect_err("should exhaust retries");
    assert_eq!(err.attempts, Some(2));
    let compaction_err = err
        .details
        .as_ref()
        .and_then(|d| d.get("compaction_error"))
        .expect("details.compaction_error must be attached");
    assert_eq!(compaction_err["attempts"], json!(2));
    assert_eq!(compaction_err["kind"], json!("upstream"));
}

#[test]
fn render_transcript_preserves_synthetic_arguments_error_and_tool_failure() {
    use loom_core::{FailureOrigin, SideEffectState, ToolFailure};

    let failure = ToolFailure::new(
        FailureOrigin::Tool,
        ErrorKind::InvalidRequest,
        false,
        SideEffectState::NotStarted,
    )
    .with_code("bad_args")
    .with_hint("fix path");

    let blob_id = "ab".repeat(32);
    let long_output = format!("handle blob:{blob_id}\n{}\nTAIL_LINE", "x".repeat(2500));
    let rendered = render_transcript(&[
        Message::assistant(vec![ContentBlock::malformed_tool_call(
            "c1",
            "read",
            "unexpected EOF",
        )]),
        Message::tool_results(vec![ContentBlock::ToolResult {
            tool_call_id: "c1".into(),
            tool_name: Some("read".into()),
            content: vec![ContentBlock::text(long_output)],
            is_error: true,
            synthetic: true,
            failure: Some(failure),
        }]),
    ]);
    assert!(
        rendered.contains("[arguments_error: unexpected EOF]"),
        "{rendered}"
    );
    assert!(rendered.contains("[synthetic]"), "{rendered}");
    assert!(
        rendered.contains("[failure: kind=invalid_request, code=bad_args, hint=fix path]"),
        "{rendered}"
    );
    let tool_line = rendered
        .lines()
        .find(|line| line.starts_with("tool_result c1"))
        .expect("tool_result line");
    let (_, body) = rendered.split_once(tool_line).unwrap();
    let body_after_colon = tool_line
        .split_once("]: ")
        .map(|(_, rest)| format!("{rest}{body}"))
        .unwrap_or_default();
    assert!(
        body_after_colon.chars().count() <= 2000,
        "truncated body including marker and handles must stay within 2000 chars, got {}",
        body_after_colon.chars().count()
    );
    assert!(
        rendered.contains(&format!("blob:{blob_id}")),
        "handle must still be preserved inside budget: {rendered}"
    );
}

#[tokio::test]
async fn summarizer_redacts_and_truncates_compaction_error_fields_and_details() {
    use loom_core::{LoomError, RetryConfig};
    use std::time::Duration;

    let mut raw = LoomError::new(
        ErrorKind::Upstream,
        format!("Bearer sk-secret-msg-9999999 {}", "m".repeat(700)),
    )
    .with_retryable(false)
    .with_details(json!({
        "api_key": "raw-api-key-secret",
        "nested": { "password": "raw-password-secret", "safe": "ok" }
    }));
    raw.provider_code = Some(format!("sk-code-secret-123456 {}", "c".repeat(200)));
    raw.request_id = Some(format!("api_key=reqsecretvalue {}", "r".repeat(300)));

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(raw)]]));
    let summarizer = ProviderSummarizer::new(provider, "m", ModelParams::default()).with_retry(
        RetryConfig::new(2, Duration::from_millis(1), Duration::from_millis(2)).with_jitter(false),
    );
    let err = summarizer
        .summarize_with_cancel(&[Message::user("hello")], &CancellationToken::new())
        .await
        .expect_err("must fail");

    let details = err.details.as_ref().expect("details present");
    assert_eq!(details["api_key"], "[REDACTED]");
    assert_eq!(details["nested"]["password"], "[REDACTED]");
    assert_eq!(details["nested"]["safe"], "ok");

    let ce = &details["compaction_error"];
    let code = ce["provider_code"].as_str().expect("provider_code");
    let req_id = ce["request_id"].as_str().expect("request_id");
    let msg = ce["message"].as_str().expect("message");

    assert!(
        code.chars().count() <= 120,
        "code len={}",
        code.chars().count()
    );
    assert!(
        req_id.chars().count() <= 240,
        "req_id len={}",
        req_id.chars().count()
    );
    assert!(
        msg.chars().count() <= 500,
        "msg len={}",
        msg.chars().count()
    );
    assert!(!code.contains("sk-code-secret-123456"), "{code}");
    assert!(!req_id.contains("reqsecretvalue"), "{req_id}");
    assert!(!msg.contains("sk-secret-msg-9999999"), "{msg}");
}

#[tokio::test]
async fn summarizer_does_not_retry_non_retryable_auth_or_content_filtered_errors() {
    use loom_core::{LoomError, RetryConfig};
    use std::time::Duration;

    for kind in [ErrorKind::Auth, ErrorKind::ContentFiltered] {
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Error(
                LoomError::new(kind, "non-retryable").with_retryable(false),
            )],
            vec![ModelEvent::Message(assistant_message(
                vec![ContentBlock::text("should not be reached")],
                Some(StopReason::EndTurn),
            ))],
        ]));
        let summarizer = ProviderSummarizer::new(provider.clone(), "m", ModelParams::default())
            .with_retry(
                RetryConfig::new(3, Duration::from_millis(1), Duration::from_millis(2))
                    .with_jitter(false),
            );
        let err = summarizer
            .summarize_with_cancel(&[Message::user("hello")], &CancellationToken::new())
            .await
            .expect_err("non-retryable error must fail immediately");
        assert_eq!(err.kind, kind);
        assert_eq!(
            provider.requests().len(),
            1,
            "non-retryable {kind:?} must not be retried"
        );
    }
}

#[tokio::test]
async fn summarizer_warm_cache_prefix_preserves_tools_system_key_and_skips_cache_write() {
    use loom_core::ToolDefinition;
    use loom_runtime::SummarizerCachePrefix;

    let provider = response_provider(
        vec![ContentBlock::text("cached summary")],
        Some(StopReason::EndTurn),
        None,
    );
    let tools = vec![ToolDefinition {
        name: "search".to_string(),
        description: "search docs".to_string(),
        parameters: json!({"type": "object"}),
    }];
    let live_system = "LIVE SYSTEM PROMPT PREFIX".to_string();
    let cache_key = "loom:session:abc123".to_string();

    let summarizer = ProviderSummarizer::new(provider.clone(), "m", ModelParams::default())
        .with_cache_prefix(SummarizerCachePrefix {
            tools: tools.clone(),
            system: Some(live_system.clone()),
            prompt_cache_key: Some(cache_key.clone()),
            provenance_formatter: None,
        });

    let messages = vec![
        Message::user("question"),
        Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "SECRET_REASONING_TRACE".to_string(),
                signature: Some("sig".to_string()),
            },
            ContentBlock::text("visible answer"),
        ]),
    ];
    let summary = summarizer.summarize(&messages).await.unwrap();
    assert_eq!(summary, "cached summary");

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.tools, tools);
    assert_eq!(request.system.as_deref(), Some(live_system.as_str()));
    assert_eq!(
        request.prompt_cache_key.as_deref(),
        Some(cache_key.as_str())
    );
    assert!(request.skip_cache_write);
    assert_eq!(request.messages.len(), 3);
    assert_eq!(request.params.tool_choice, Some(ToolChoice::None));
    assert_eq!(join_text(&request.messages[0]), "question");
    assert_eq!(join_text(&request.messages[1]), "visible answer");
    assert!(
        !request.messages[1]
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Thinking { .. })),
        "thinking blocks must be stripped from warm-cache prefix"
    );
    let instruction = join_text(&request.messages[2]);
    assert!(
        instruction.contains("summarize conversations"),
        "{instruction}"
    );
    assert!(
        instruction.contains("Do not call any tools"),
        "{instruction}"
    );
}

#[tokio::test]
async fn summarizer_warm_prefix_anchors_anthropic_cache_breakpoint_before_instruction() {
    use loom_core::ToolDefinition;
    use loom_providers::{CacheRetention, build_anthropic_messages_request_with_retention};
    use loom_runtime::SummarizerCachePrefix;

    let provider = response_provider(
        vec![ContentBlock::text("warm summary")],
        Some(StopReason::EndTurn),
        None,
    );
    let tools = vec![ToolDefinition {
        name: "search".to_string(),
        description: "search docs".to_string(),
        parameters: json!({"type": "object"}),
    }];
    let live_system = "LIVE SYSTEM PROMPT PREFIX".to_string();
    let summarizer = ProviderSummarizer::new(
        provider.clone(),
        "claude-sonnet-4-5",
        ModelParams::default(),
    )
    .with_cache_prefix(SummarizerCachePrefix {
        tools: tools.clone(),
        system: Some(live_system.clone()),
        prompt_cache_key: Some("session-abc".to_string()),
        provenance_formatter: None,
    });

    let messages = vec![
        Message::user("find the bug"),
        Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "INTERNAL_THOUGHT".to_string(),
                signature: Some("sig".to_string()),
            },
            ContentBlock::text("calling search"),
            ContentBlock::tool_call("call_1", "search", json!({"q": "bug"})),
        ]),
        Message::tool_results(vec![ContentBlock::tool_result(
            "call_1",
            Some("search".to_string()),
            vec![ContentBlock::text("found in lib.rs:10")],
            false,
        )]),
        Message::assistant_text("I see the bug in lib.rs:10."),
    ];
    let summary = summarizer.summarize(&messages).await.unwrap();
    assert_eq!(summary, "warm summary");

    let captured = &provider.requests()[0];
    assert_eq!(captured.messages.len(), 5);
    assert!(captured.skip_cache_write);
    assert_eq!(captured.system.as_deref(), Some(live_system.as_str()));
    assert_eq!(captured.tools, tools);

    let body =
        build_anthropic_messages_request_with_retention(captured, CacheRetention::Short, None)
            .expect("valid anthropic request");

    let wire_msgs = body["messages"].as_array().expect("messages array");
    assert_eq!(wire_msgs.len(), 5);
    assert!(
        !wire_msgs[1]["content"]
            .to_string()
            .contains("INTERNAL_THOUGHT"),
        "thinking block must not appear in wire request"
    );
    assert!(
        wire_msgs[2]["content"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .get("cache_control")
            .is_some(),
        "skip_cache_write must place cache_control on last user-role S2 conversation message (matching live cache anchor): {wire_msgs:#?}"
    );
    assert!(
        wire_msgs[3]["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|block| block.get("cache_control").is_none()),
        "assistant message after warm cache anchor must NOT carry cache_control: {wire_msgs:#?}"
    );
    assert!(
        wire_msgs[4]["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|block| block.get("cache_control").is_none()),
        "trailing summarization instruction must NOT carry cache_control: {wire_msgs:#?}"
    );
    assert_eq!(body["tool_choice"], json!({"type": "none"}));

    // Invalid prefix (unclosed ToolCall) cleanly falls back to flattened single message.
    let fallback_provider = response_provider(
        vec![ContentBlock::text("fallback summary")],
        Some(StopReason::EndTurn),
        None,
    );
    let fallback = ProviderSummarizer::new(
        fallback_provider.clone(),
        "claude-sonnet-4-5",
        ModelParams::default(),
    )
    .with_cache_prefix(SummarizerCachePrefix {
        tools,
        system: Some(live_system),
        prompt_cache_key: None,
        provenance_formatter: None,
    });
    let unclosed = vec![
        Message::user("hi"),
        Message::assistant(vec![ContentBlock::tool_call("orphan", "search", json!({}))]),
    ];
    assert_eq!(
        fallback.summarize(&unclosed).await.unwrap(),
        "fallback summary"
    );
    assert_eq!(fallback_provider.requests()[0].messages.len(), 1);
}

#[tokio::test]
async fn warm_prefix_falls_back_to_flattened_transcript_on_malformed_tool_sequences() {
    use loom_core::{Role, ToolDefinition};
    use loom_runtime::SummarizerCachePrefix;

    let tools = vec![ToolDefinition {
        name: "search".to_string(),
        description: "search docs".to_string(),
        parameters: json!({"type": "object"}),
    }];
    let live_system = "LIVE SYSTEM PROMPT PREFIX".to_string();

    let cases: Vec<(&str, Vec<Message>)> = vec![
        (
            "orphan tool result",
            vec![
                Message::user("hi"),
                Message::tool_results(vec![ContentBlock::tool_result(
                    "orphan",
                    Some("search".to_string()),
                    vec![ContentBlock::text("stale result")],
                    false,
                )]),
            ],
        ),
        (
            "mismatched tool call id",
            vec![
                Message::user("hi"),
                Message::assistant(vec![ContentBlock::tool_call("c1", "search", json!({}))]),
                Message::tool_results(vec![ContentBlock::tool_result(
                    "c2",
                    Some("search".to_string()),
                    vec![ContentBlock::text("wrong id")],
                    false,
                )]),
            ],
        ),
        (
            "blank tool call id",
            vec![
                Message::user("hi"),
                Message::assistant(vec![ContentBlock::tool_call("   ", "search", json!({}))]),
                Message::tool_results(vec![ContentBlock::tool_result(
                    "   ",
                    Some("search".to_string()),
                    vec![ContentBlock::text("result")],
                    false,
                )]),
            ],
        ),
        (
            "blank tool call name",
            vec![
                Message::user("hi"),
                Message::assistant(vec![ContentBlock::tool_call("c1", "  ", json!({}))]),
                Message::tool_results(vec![ContentBlock::tool_result(
                    "c1",
                    Some("  ".to_string()),
                    vec![ContentBlock::text("result")],
                    false,
                )]),
            ],
        ),
        (
            "duplicate open tool call id",
            vec![
                Message::user("hi"),
                Message::assistant(vec![
                    ContentBlock::tool_call("dup", "search", json!({})),
                    ContentBlock::tool_call("dup", "search", json!({})),
                ]),
                Message::tool_results(vec![ContentBlock::tool_result(
                    "dup",
                    Some("search".to_string()),
                    vec![ContentBlock::text("result")],
                    false,
                )]),
            ],
        ),
        (
            "user message carrying tool result",
            vec![Message::new(
                Role::User,
                vec![
                    ContentBlock::text("hi"),
                    ContentBlock::tool_result(
                        "c1",
                        Some("search".to_string()),
                        vec![ContentBlock::text("unexpected")],
                        false,
                    ),
                ],
            )],
        ),
        (
            "user message carrying tool call",
            vec![Message::new(
                Role::User,
                vec![ContentBlock::tool_call("c1", "search", json!({}))],
            )],
        ),
        (
            "assistant message carrying tool result",
            vec![
                Message::user("hi"),
                Message::assistant(vec![ContentBlock::tool_result(
                    "c1",
                    Some("search".to_string()),
                    vec![ContentBlock::text("unexpected")],
                    false,
                )]),
            ],
        ),
        (
            "tool message carrying non-tool-result block",
            vec![
                Message::user("hi"),
                Message::assistant(vec![ContentBlock::tool_call("c1", "search", json!({}))]),
                Message::new(
                    Role::Tool,
                    vec![
                        ContentBlock::tool_result(
                            "c1",
                            Some("search".to_string()),
                            vec![ContentBlock::text("ok")],
                            false,
                        ),
                        ContentBlock::text("stray text"),
                    ],
                ),
            ],
        ),
        (
            "empty tool message",
            vec![
                Message::user("hi"),
                Message::assistant(vec![ContentBlock::tool_call("c1", "search", json!({}))]),
                Message::new(Role::Tool, Vec::new()),
            ],
        ),
    ];

    for (label, messages) in cases {
        let provider = response_provider(
            vec![ContentBlock::text("fallback summary")],
            Some(StopReason::EndTurn),
            None,
        );
        let summarizer = ProviderSummarizer::new(
            provider.clone(),
            "claude-sonnet-4-5",
            ModelParams::default(),
        )
        .with_cache_prefix(SummarizerCachePrefix {
            tools: tools.clone(),
            system: Some(live_system.clone()),
            prompt_cache_key: None,
            provenance_formatter: None,
        });
        assert_eq!(
            summarizer.summarize(&messages).await.unwrap(),
            "fallback summary",
            "case `{label}` must summarize cleanly via fallback"
        );
        let requests = provider.requests();
        assert_eq!(requests.len(), 1, "case `{label}`");
        assert_eq!(
            requests[0].messages.len(),
            1,
            "case `{label}` must fall back to a single flattened user message"
        );
        assert_eq!(requests[0].messages[0].role, Role::User, "case `{label}`");
    }
}
