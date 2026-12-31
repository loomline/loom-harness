use super::*;

#[tokio::test]
async fn resume_restores_persisted_model_change() {
    let (_dir, workspace) = make_workspace();
    let provider1 = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider1)
        .build()
        .unwrap();
    session.switch_model("mock-other").unwrap();
    let id = session.session_id().to_string();
    drop(session);

    let provider2 = Arc::new(ScriptedProvider::new(vec![assistant_text("resumed")]));
    let mut resumed = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider2.clone())
        .resume(&id)
        .build()
        .unwrap();
    assert_eq!(resumed.model(), "mock-other");
    assert_eq!(resumed.provider_name(), "openai");
    assert_eq!(resumed.config().model.as_deref(), Some("mock-other"));

    assert_eq!(
        run(&mut resumed, "hello").await.0,
        AgentEndReason::Completed
    );
    let requests = provider2.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "mock-other");
}

#[tokio::test]
async fn resume_invalid_persisted_model_falls_back_to_config() {
    let (_dir, workspace) = make_workspace();
    let provider1 = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider1)
        .build()
        .unwrap();
    let id = session.session_id().to_string();
    drop(session);

    let store = FileSessionStore::new(sessions_dir(&workspace));
    store
        .append(
            &id,
            EntryKind::ModelChange {
                model: "totally-unknown-model".to_string(),
                provider: None,
            },
        )
        .unwrap();

    let mut resume_config = test_config();
    resume_config.provider = None;
    let provider2 = Arc::new(ScriptedProvider::new(vec![]));
    let resumed = CodingSession::builder(&workspace)
        .config(resume_config)
        .provider(provider2)
        .resume(&id)
        .build()
        .unwrap();
    assert_eq!(resumed.model(), "test-model");
    assert_eq!(resumed.provider_name(), "openai");
}

#[tokio::test]
async fn resume_explicit_model_overrides_persisted_model_change() {
    let (_dir, workspace) = make_workspace();
    let provider1 = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider1)
        .build()
        .unwrap();
    session.switch_model("mock-other").unwrap();
    let id = session.session_id().to_string();
    drop(session);

    let mut resume_config = test_config();
    resume_config.model = Some("test-model".to_string());
    let provider2 = Arc::new(ScriptedProvider::new(vec![]));
    let resumed = CodingSession::builder(&workspace)
        .config(resume_config.clone())
        .explicit_model()
        .provider(provider2)
        .resume(&id)
        .build()
        .unwrap();
    assert_eq!(resumed.model(), "test-model");
    assert_eq!(resumed.config().model.as_deref(), Some("test-model"));
    drop(resumed);

    let catalog = loom_coding_agent::config::build_catalog(&resume_config);
    let resolved = loom_coding_agent::config::resolve_model(&resume_config, &catalog).unwrap();
    let provider3 = Arc::new(ScriptedProvider::new(vec![]));
    let resumed_ordered = CodingSession::builder(&workspace)
        .config(resume_config)
        .explicit_model()
        .resolved(resolved)
        .provider(provider3)
        .resume(&id)
        .build()
        .unwrap();
    assert_eq!(resumed_ordered.model(), "test-model");
}

#[tokio::test]
async fn resume_with_provider_continues_session() {
    let (_dir, workspace) = make_workspace();
    let provider1 = Arc::new(ScriptedProvider::new(vec![assistant_text("first")]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider1)
        .build()
        .unwrap();
    assert_eq!(
        run(&mut session, "hello").await.0,
        AgentEndReason::Completed
    );
    let id = session.session_id().to_string();
    let before = session.project().unwrap();
    drop(session);

    let provider2 = Arc::new(ScriptedProvider::new(vec![assistant_text("second")]));
    let mut resumed = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider2.clone())
        .resume(&id)
        .build()
        .unwrap();
    assert_eq!(resumed.session_id(), id);
    assert_eq!(resumed.project().unwrap(), before);

    assert_eq!(
        run(&mut resumed, "again").await.0,
        AgentEndReason::Completed
    );
    let requests = provider2.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .system
            .as_deref()
            .is_some_and(|s| s.contains("# Role"))
    );
    let messages = &requests[0].messages;
    assert_eq!(messages[0], Message::user("hello"));
    assert_eq!(messages[1], Message::assistant_text("first"));
    assert_eq!(messages[2], Message::user("again"));

    let after = resumed.project().unwrap();
    assert_eq!(after.len(), 4);
    assert_eq!(after[0], Message::user("hello"));
    assert_eq!(after[1], Message::assistant_text("first"));
    assert_eq!(after[2], Message::user("again"));
    assert_eq!(after[3], Message::assistant_text("second"));
}

#[tokio::test]
async fn resume_missing_session_returns_session_error() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let err = match CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .resume("does-not-exist")
        .build()
    {
        Ok(_) => panic!("expected resume to fail"),
        Err(err) => err,
    };
    assert!(err.kind == loom_core::ErrorKind::Session);
}

#[test]
fn system_prompt_is_deterministic_without_duplicate_tools_section() {
    let definitions = vec![ToolDefinition {
        name: "read".to_string(),
        description: "Read a file".to_string(),
        parameters: json!({}),
    }];
    let resources = loom_resources::ResourceSet::default();
    let a = build_system_prompt(Path::new("/tmp/ws"), &definitions, &resources);
    let b = build_system_prompt(Path::new("/tmp/ws"), &definitions, &resources);
    assert_eq!(a, b);
    assert!(a.contains("# Role"));
    assert!(a.contains("loom"));
    assert!(a.contains("# Workspace"));
    assert!(a.contains("/tmp/ws"));
    assert!(!a.contains("# Tools"));
    assert!(!a.contains("- read: Read a file"));
    assert!(a.contains("# Guidelines"));
}

#[test]
fn render_transcript_formats_blocks() {
    let messages = vec![
        Message::user("hello"),
        Message::new(
            Role::Assistant,
            vec![
                ContentBlock::thinking("hmm"),
                ContentBlock::tool_call("c1", "read", json!({"path": "a.txt"})),
            ],
        ),
        Message::tool_results(vec![ContentBlock::tool_result(
            "c1",
            Some("read".to_string()),
            vec![ContentBlock::text("contents")],
            true,
        )]),
    ];
    let transcript = render_transcript(&messages);
    assert!(transcript.contains("[user]\nhello"));
    assert!(
        transcript.contains("[assistant]\ntool_call read(c1): {\"path\":\"a.txt\"}"),
        "thinking blocks must be omitted from the summarizer transcript: {transcript}"
    );
    assert!(!transcript.contains("hmm"));
    assert!(transcript.contains("[tool]\ntool_result c1 [error]: contents"));
    assert_eq!(
        render_transcript(&[Message::user("a"), Message::user("b")]),
        "[user]\na\n\n[user]\nb"
    );
}

#[tokio::test]
async fn provider_summarizer_sends_transcript_and_collects_text() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "ignored".to_string(),
        },
        ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("the "),
            ContentBlock::text("summary"),
        ])),
    ]]));
    let summarizer =
        ProviderSummarizer::new(provider.clone(), "test-model", ModelParams::default());
    let summary = summarizer.summarize(&[Message::user("hi")]).await.unwrap();
    assert_eq!(summary, "the summary");

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "test-model");
    assert!(
        requests[0]
            .system
            .as_deref()
            .is_some_and(|system| system.contains("summarize"))
    );
    assert_eq!(requests[0].messages, vec![Message::user("[user]\nhi")]);
    assert!(requests[0].tools.is_empty());
}

fn summarizer_with(responses: Vec<Vec<ModelEvent>>) -> ProviderSummarizer {
    let provider = Arc::new(ScriptedProvider::new(responses));
    ProviderSummarizer::new(provider, "test-model", ModelParams::default()).with_retry(
        loom_core::RetryConfig {
            max_retries: 0,
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn provider_summarizer_errors() {
    let summarizer = summarizer_with(vec![vec![ModelEvent::Error(LoomError::provider("boom"))]]);
    let err = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert_eq!(err.kind, loom_core::ErrorKind::Upstream);
    assert_eq!(err.message, "boom");
    assert!(err.retryable);
    assert!(
        err.details
            .as_ref()
            .and_then(|d| d.get("compaction_error"))
            .is_some()
    );

    let summarizer = summarizer_with(vec![vec![]]);
    let err = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert_eq!(err.kind, loom_core::ErrorKind::Upstream);
    assert_eq!(err.message, "summarizer stream ended without a message");
    assert!(err.retryable);
    assert!(
        err.details
            .as_ref()
            .and_then(|d| d.get("compaction_error"))
            .is_some()
    );

    let summarizer = summarizer_with(vec![assistant_text("   ")]);
    let err = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert_eq!(err.kind, loom_core::ErrorKind::Upstream);
    assert_eq!(err.message, "summarizer returned no text");
    assert!(!err.retryable);
    assert!(
        err.details
            .as_ref()
            .and_then(|d| d.get("compaction_error"))
            .is_some()
    );
}

#[tokio::test]
async fn provider_summarizer_includes_custom_instructions() {
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("summary")]));
    let summarizer =
        ProviderSummarizer::new(provider.clone(), "test-model", ModelParams::default());
    let summary = summarizer
        .summarize_with_instructions_and_cancel(
            &[Message::user("hi")],
            Some("KEEP_SENTINEL"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(summary, "summary");
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(
        system.contains("KEEP_SENTINEL"),
        "custom instructions must reach the summarizer prompt: {system}"
    );
}

#[test]
fn render_transcript_truncates_large_tool_results() {
    let huge = "x".repeat(5000);
    let messages = vec![Message::tool_results(vec![ContentBlock::tool_result(
        "c1",
        Some("read".to_string()),
        vec![ContentBlock::text(huge)],
        false,
    )])];
    let transcript = render_transcript(&messages);
    assert!(
        !transcript.contains(&"x".repeat(2001)),
        "tool result text must be truncated to 2000 chars"
    );
    assert!(transcript.contains("truncated"));
}

#[tokio::test]
async fn provider_summarizer_rejects_truncated_and_tool_call_responses() {
    let mut truncated = Message::assistant(vec![ContentBlock::text("partial summary")]);
    truncated.stop_reason = Some(StopReason::MaxTokens);
    let summarizer = summarizer_with(vec![vec![ModelEvent::Message(truncated)]]);
    let error = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert!(
        error.message.contains("truncated"),
        "max_tokens summary must be rejected: {error:?}"
    );

    let tool_call = Message::assistant(vec![
        ContentBlock::text("summary with call"),
        ContentBlock::tool_call("c1", "read", json!({})),
    ]);
    let summarizer = summarizer_with(vec![vec![ModelEvent::Message(tool_call)]]);
    let error = summarizer
        .summarize(&[Message::user("hi")])
        .await
        .unwrap_err();
    assert!(
        error.message.contains("tool"),
        "tool-call summary must be rejected: {error:?}"
    );
}

#[tokio::test]
async fn provider_summarizer_turn_prefix_uses_dedicated_prompt() {
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text(
        "prefix summary",
    )]));
    let summarizer =
        ProviderSummarizer::new(provider.clone(), "test-model", ModelParams::default());
    let summary = summarizer
        .summarize_turn_prefix_with_cancel(
            &[Message::user("hi")],
            Some("FOCUS_SENTINEL"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(summary, "prefix summary");
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(system.contains("Original Request"), "{system}");
    assert!(system.contains("FOCUS_SENTINEL"), "{system}");
    assert_eq!(requests[0].messages, vec![Message::user("[user]\nhi")]);
}

#[tokio::test]
async fn summary_system_prompt_uses_structured_checkpoint_format() {
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("summary")]));
    let summarizer =
        ProviderSummarizer::new(provider.clone(), "test-model", ModelParams::default());
    summarizer.summarize(&[Message::user("hi")]).await.unwrap();
    let system = provider.requests()[0].system.clone().unwrap_or_default();
    for heading in [
        "## Goal",
        "## Constraints & Preferences",
        "## Progress",
        "## Key Decisions",
        "## Next Steps",
        "## Critical Context",
    ] {
        assert!(system.contains(heading), "missing {heading}: {system}");
    }
}
