mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, Message, ModelEvent,
    PermissionDecision, PermissionRequest, PromptSection, Role, Usage,
};
use loom_ext::abi::{InputDelivery, InputOutcome, InputRefusal, InputRequest, TransientRefusal};
use loom_ext_host::InputAdmitter;
use loom_runtime::{
    ExtensionHostSpec, InMemoryRuntimeSource, PermissionOverlay, PromptParts, RuntimeHooks,
};
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;
use serde_json::json;
use support::{
    CountingMiddleware, HangingProvider, HostEnv, HostPromptHook, HostTool, STATE_DIR_NAME,
    abi_manifest, host_config,
};

#[tokio::test]
async fn scripted_turn_uses_injected_services_and_persists_entries() {
    let env = HostEnv::new();
    assert_eq!(env.paths().state_dir(), env.workspace.join(STATE_DIR_NAME));
    assert_eq!(env.paths().config_dir(), Some(env.config_dir.as_path()));

    let provider = Arc::new(ScriptedProvider::new(vec![{
        let mut message = loom_core::Message::assistant_text("secondary host reply");
        message.usage = Some(Usage {
            input_tokens: 321,
            output_tokens: 7,
            ..Default::default()
        });
        vec![ModelEvent::Message(message)]
    }]));
    let config = host_config("host-model", Some("bypass"));
    let hooks = RuntimeHooks::new().with_prompt_parts(PromptParts::new().with_role(
        PromptSection::new("role", "Role", "you are a secondary host"),
    ));
    let mut session = env.start(
        config,
        "host-model",
        Some(provider.clone()),
        env.options(),
        hooks,
    );

    let mut events: Vec<AgentEvent> = Vec::new();
    let reason = session
        .run_turn("hello host", CancellationToken::new(), &mut |event| {
            events.push(event.clone())
        })
        .await
        .unwrap();

    assert_eq!(reason, AgentEndReason::Completed);
    assert!(matches!(events.first(), Some(AgentEvent::AgentStart)));
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::MessageEnd { .. }))
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "host-model");
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(system.contains("you are a secondary host"), "{system}");

    let projected = session.project().unwrap();
    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0].role, Role::User);
    assert_eq!(projected[1].role, Role::Assistant);
    assert!(projected[1].content.iter().any(|block| matches!(
        block,
        ContentBlock::Text { text } if text == "secondary host reply"
    )));

    let entries = env.store.entries(session.session_id()).unwrap();
    assert!(matches!(entries[0].kind, EntryKind::ModelChange { .. }));
    assert!(matches!(
        entries[1].kind,
        EntryKind::InvocationStarted { .. }
    ));
    assert!(matches!(entries[2].kind, EntryKind::Message { .. }));
    assert!(matches!(entries[3].kind, EntryKind::Message { .. }));
    assert!(matches!(entries[4].kind, EntryKind::Usage { .. }));
    assert!(
        entries
            .iter()
            .any(|e| matches!(e.kind, EntryKind::PromptSnapshot { .. }))
    );
    assert!(matches!(
        entries.last().unwrap().kind,
        EntryKind::InvocationEnded { .. }
    ));
    assert_eq!(env.store.sessions().len(), 1);

    let usage = session.latest_usage().unwrap().unwrap();
    assert_eq!(usage.prompt_tokens(), 321);
    let snapshot = session.latest_prompt_snapshot().unwrap().unwrap();
    assert!(snapshot.prompt.contains("you are a secondary host"));
}

struct HostOverlay {
    calls: AtomicUsize,
    tools: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl PermissionOverlay for HostOverlay {
    fn overlay(
        &self,
        request: &PermissionRequest,
        base: PermissionDecision,
        _base_has_matching_rule: bool,
    ) -> PermissionDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.tools.lock().unwrap().push(request.tool_name.clone());
        if request.tool_name == "host-tool" {
            PermissionDecision::allow()
        } else {
            base
        }
    }
}

#[tokio::test]
async fn host_tool_prompt_hook_middleware_and_permission_overlay_run_tool_turn() {
    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(loom_core::Message::assistant(vec![
            ContentBlock::tool_call("call-host", "host-tool", json!({"value": 42})),
        ]))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "done",
        ))],
    ]));
    let middleware_calls = Arc::new(AtomicUsize::new(0));
    let overlay = Arc::new(HostOverlay {
        calls: AtomicUsize::new(0),
        tools: std::sync::Mutex::new(Vec::new()),
    });
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(HostTool::new("host-tool", "host-tool:ok")))
        .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            "secondary host prompt part",
        )))
        .with_hook(Arc::new(HostPromptHook))
        .with_extra_middleware(Arc::new(CountingMiddleware {
            calls: middleware_calls.clone(),
        }))
        .with_permission_overlay(overlay.clone());
    let config = host_config("host-model", Some("dont-ask"));
    let mut session = env.start(
        config,
        "host-model",
        Some(provider.clone()),
        env.options(),
        hooks,
    );

    let mut events: Vec<AgentEvent> = Vec::new();
    let reason = session
        .run_turn("run host tool", CancellationToken::new(), &mut |event| {
            events.push(event.clone())
        })
        .await
        .unwrap();

    assert_eq!(reason, AgentEndReason::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolExecutionEnd {
            tool_name,
            result,
            is_error: false,
            ..
        } if tool_name == "host-tool"
            && result.content.iter().any(|block| matches!(block, ContentBlock::Text { text } if text == "host-tool:ok"))
    )));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(system.contains("secondary host prompt part"), "{system}");
    assert!(system.contains("secondary host hook prompt"), "{system}");
    assert_eq!(middleware_calls.load(Ordering::SeqCst), 2);
    assert_eq!(overlay.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *overlay.tools.lock().unwrap(),
        vec!["host-tool".to_string()]
    );

    let projected = session.project().unwrap();
    let roles: Vec<Role> = projected.iter().map(|message| message.role).collect();
    assert_eq!(
        roles,
        vec![Role::User, Role::Assistant, Role::Tool, Role::Assistant]
    );
    assert!(projected.iter().any(|message| {
        message.content.iter().any(|block| matches!(
            block,
            ContentBlock::ToolResult {
                tool_call_id,
                is_error: false,
                content,
                ..
            } if tool_call_id == "call-host"
                && content.iter().any(|inner| matches!(inner, ContentBlock::Text { text } if text == "host-tool:ok"))
        ))
    }));
    assert_eq!(
        session.tool_origins().get("host-tool"),
        Some(&loom_core::ToolOrigin::Builtin)
    );
}

fn message_has_text(message: &Message, expected: &str) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text { text } if text == expected))
}

struct EmptyExt;

#[async_trait::async_trait]
impl loom_ext_host::NativeExtension for EmptyExt {
    fn id(&self) -> &str {
        "fake-ext"
    }

    fn origin(&self) -> loom_ext::abi::ExtensionOrigin {
        loom_ext::abi::ExtensionOrigin::extension("fake-ext")
    }

    fn manifest(&self) -> loom_ext::abi::AbiManifest {
        abi_manifest("fake-ext", "native")
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn loom_ext::abi::HostServiceRouter>,
    ) -> Result<loom_ext::abi::ExtensionContribution, loom_core::LoomError> {
        Ok(loom_ext::abi::ExtensionContribution::new(
            "fake-ext",
            self.origin(),
        ))
    }
}

fn extension_spec() -> ExtensionHostSpec {
    let adapter =
        Arc::new(loom_ext_host::StaticRustAdapter::new().with_extension(Arc::new(EmptyExt)));
    let specs = adapter.extension_specs();
    ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(Arc::new(InMemoryRuntimeSource::new(specs)))
}

#[tokio::test]
async fn steering_handle_delivers_and_persists_input_during_active_turn() {
    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let config = host_config("host-model", Some("bypass"));
    let mut session = env.start(
        config,
        "host-model",
        Some(provider.clone()),
        env.options(),
        RuntimeHooks::new(),
    );
    let handle = session.steering_handle();
    let mut steered = false;
    let mut events = Vec::new();
    let reason = session
        .run_turn("start", CancellationToken::new(), &mut |event| {
            if !steered
                && let AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                steered = true;
                handle.steer("steered secondary input");
            }
            events.push(event.clone());
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(steered);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    )));
    assert!(session.is_session_idle());

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let last = requests[1].messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(
        last.content,
        vec![ContentBlock::text("steered secondary input")]
    );
    let projected = session.project().unwrap();
    let roles: Vec<Role> = projected.iter().map(|message| message.role).collect();
    assert_eq!(
        roles,
        vec![Role::User, Role::Assistant, Role::User, Role::Assistant]
    );
    assert_eq!(
        projected[2].content,
        vec![ContentBlock::text("steered secondary input")]
    );
    let entries = env.store.entries(session.session_id()).unwrap();
    let user_texts = |text: &str| {
        entries
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.kind,
                    EntryKind::Message { message }
                        if message.role == Role::User && message_has_text(message, text)
                )
            })
            .count()
    };
    assert_eq!(user_texts("start"), 1);
    assert_eq!(user_texts("steered secondary input"), 1);
}

#[tokio::test]
async fn abort_active_turn_cancels_turn_and_clears_extension_turn_guard() {
    let env = HostEnv::new();
    let provider = Arc::new(HangingProvider::new());
    let config = host_config("host-model", Some("bypass"));
    let options = env.options().with_extension_host_spec(extension_spec());
    let mut session = env.start(
        config,
        "host-model",
        Some(provider.clone()),
        options,
        RuntimeHooks::new(),
    );
    let controller = session.extension_controller().cloned().unwrap();
    let admitter = controller.admitter.clone();
    let session_id = session.session_id().to_string();
    let aborted = Arc::new(Mutex::new(None));
    let abort_slot = aborted.clone();
    let mut events = Vec::new();
    let reason = session
        .run_turn("blocking turn", CancellationToken::new(), &mut |event| {
            if matches!(event, AgentEvent::MessageUpdate { .. }) {
                let mut slot = abort_slot.lock().unwrap();
                if slot.is_none() {
                    let cancel = admitter.active_cancel(&session_id);
                    *slot = Some(cancel.is_some());
                    if let Some(cancel) = cancel {
                        cancel.cancel();
                    }
                }
            }
            events.push(event.clone());
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Cancelled);
    assert_eq!(*aborted.lock().unwrap(), Some(true));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        }
    )));
    assert!(
        !session.abort_active_turn(),
        "abort must be a no-op after the turn"
    );
    assert!(session.is_session_idle());
    let scope = session.main_scope();
    let late_steer = admitter
        .admit(
            &scope,
            "fake-ext",
            &InputRequest::new(
                "steer",
                InputDelivery::Steer,
                "after-abort-steer",
                AgentInput::text("late steer"),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        late_steer,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Interrupted))
    );

    provider.set_hanging(false);
    let reason = session
        .run_turn("second", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(provider.request_count(), 2);
    assert_eq!(session.last_trigger(), "user");
    let idle_steer = admitter
        .admit(
            &session.main_scope(),
            "fake-ext",
            &InputRequest::new(
                "steer",
                InputDelivery::Steer,
                "idle-steer",
                AgentInput::text("idle steer"),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        idle_steer,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::NoActiveTurn))
    );
}

#[tokio::test]
async fn cancel_token_ends_turn_and_clears_extension_turn_guard() {
    let env = HostEnv::new();
    let provider = Arc::new(HangingProvider::new());
    let config = host_config("host-model", Some("bypass"));
    let options = env.options().with_extension_host_spec(extension_spec());
    let mut session = env.start(
        config,
        "host-model",
        Some(provider.clone()),
        options,
        RuntimeHooks::new(),
    );
    let admitter = session
        .extension_controller()
        .cloned()
        .unwrap()
        .admitter
        .clone();
    let cancel = CancellationToken::new();
    let cancel_in_turn = cancel.clone();
    let mut events = Vec::new();
    let reason = session
        .run_turn("cancel me", cancel, &mut |event| {
            if matches!(event, AgentEvent::MessageUpdate { .. }) {
                cancel_in_turn.cancel();
            }
            events.push(event.clone());
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Cancelled);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        }
    )));
    assert!(!session.abort_active_turn());
    assert!(session.is_session_idle());
    let late_steer = admitter
        .admit(
            &session.main_scope(),
            "fake-ext",
            &InputRequest::new(
                "steer",
                InputDelivery::Steer,
                "after-cancel-steer",
                AgentInput::text("late steer"),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        late_steer,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Interrupted))
    );

    provider.set_hanging(false);
    let reason = session
        .run_turn("second", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let idle_steer = admitter
        .admit(
            &session.main_scope(),
            "fake-ext",
            &InputRequest::new(
                "steer",
                InputDelivery::Steer,
                "idle-steer",
                AgentInput::text("idle steer"),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        idle_steer,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::NoActiveTurn))
    );
}

struct RecordingCompactionMiddleware {
    calls: Arc<AtomicUsize>,
    marker: &'static str,
}

#[async_trait::async_trait]
impl loom_core::Middleware for RecordingCompactionMiddleware {
    async fn compaction(
        &self,
        _ctx: &loom_core::MiddlewareContext<'_>,
        messages: Vec<Message>,
        next: loom_core::Next<Vec<Message>, Result<String, loom_core::LoomError>>,
    ) -> Result<String, loom_core::LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let summary = next.call(messages).await??;
        Ok(format!("{}:{summary}", self.marker))
    }
}

struct StubCompactionSummarizer;

#[async_trait::async_trait]
impl loom_session::Summarizer for StubCompactionSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, loom_core::LoomError> {
        Ok("stub-summary".to_string())
    }
}

struct RecordingCompactionHandler {
    triggers: Arc<Mutex<Vec<loom_core::CompactionTrigger>>>,
    instructions: Arc<Mutex<Vec<Option<String>>>>,
}

#[async_trait::async_trait]
impl loom_compaction::CompactionHandler for RecordingCompactionHandler {
    async fn compact(
        &self,
        trigger: loom_core::CompactionTrigger,
    ) -> Result<Option<Vec<Message>>, loom_core::LoomError> {
        self.compact_with_options_and_cancel(trigger, None, &CancellationToken::new())
            .await
    }

    async fn compact_with_options_and_cancel(
        &self,
        trigger: loom_core::CompactionTrigger,
        instructions: Option<&str>,
        _cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, loom_core::LoomError> {
        self.triggers.lock().unwrap().push(trigger);
        self.instructions
            .lock()
            .unwrap()
            .push(instructions.map(str::to_string));
        Ok(None)
    }
}

fn compact_host_config(context_window: usize) -> loom_runtime::RuntimeConfig {
    let mut config = host_config("host-model", Some("bypass"));
    let model = &mut config.providers.get_mut("host-openai").unwrap().models[0];
    model.context_window = Some(context_window);
    model.max_output_tokens = Some(context_window);
    config.compaction = Some(loom_runtime::CompactionSettings {
        reserve_ratio: Some(0.0),
        keep_turns: Some(1),
        keep_recent_tokens: Some(0),
    });
    config
}

fn seed_two_turns(store: &dyn loom_session::SessionStore, session_id: &str) {
    for message in [
        Message::user("u1"),
        Message::assistant_text("a1"),
        Message::user("u2"),
        Message::assistant_text("a2"),
    ] {
        store
            .append(session_id, EntryKind::Message { message })
            .unwrap();
    }
}

#[tokio::test]
async fn compaction_middleware_runs_on_manual_threshold_and_overflow_compaction() {
    // 1. Threshold compaction during run_turn.
    {
        let env = HostEnv::new();
        let mw_calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("after-threshold"),
        )]]));
        let hooks = RuntimeHooks::new()
            .with_session_compaction(true)
            .without_hard_input_limit()
            .with_extra_middleware(Arc::new(RecordingCompactionMiddleware {
                calls: mw_calls.clone(),
                marker: "mw",
            }));
        let options = env
            .options()
            .with_summarizer(Arc::new(StubCompactionSummarizer));
        let mut session = env.start(
            compact_host_config(1),
            "host-model",
            Some(provider),
            options,
            hooks,
        );
        seed_two_turns(session.store().as_ref(), session.session_id());

        let reason = session
            .run_turn("u3", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Completed);
        assert_eq!(mw_calls.load(Ordering::SeqCst), 1);
        let summary = env
            .store
            .entries(session.session_id())
            .unwrap()
            .into_iter()
            .find_map(|entry| match entry.kind {
                EntryKind::Compaction { summary, .. } => Some(summary),
                _ => None,
            })
            .expect("threshold compaction entry");
        assert_eq!(summary, "mw:stub-summary");
    }

    // 2. Overflow compaction during run_turn (large window so threshold skips).
    {
        let env = HostEnv::new();
        let mw_calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Error(loom_core::LoomError::context_overflow(
                "too long",
            ))],
            vec![ModelEvent::Message(Message::assistant_text(
                "after-overflow",
            ))],
        ]));
        let hooks = RuntimeHooks::new()
            .with_session_compaction(true)
            .without_hard_input_limit()
            .with_extra_middleware(Arc::new(RecordingCompactionMiddleware {
                calls: mw_calls.clone(),
                marker: "mw",
            }));
        let options = env
            .options()
            .with_summarizer(Arc::new(StubCompactionSummarizer));
        let mut session = env.start(
            compact_host_config(10_000),
            "host-model",
            Some(provider),
            options,
            hooks,
        );
        seed_two_turns(session.store().as_ref(), session.session_id());

        let reason = session
            .run_turn("u3", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Completed);
        assert_eq!(mw_calls.load(Ordering::SeqCst), 1);
        let summary = env
            .store
            .entries(session.session_id())
            .unwrap()
            .into_iter()
            .find_map(|entry| match entry.kind {
                EntryKind::Compaction { summary, .. } => Some(summary),
                _ => None,
            })
            .expect("overflow compaction entry");
        assert_eq!(summary, "mw:stub-summary");
    }

    // 3. Manual compaction via RuntimeSession::compact_with_options_and_cancel.
    {
        let env = HostEnv::new();
        let mw_calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        let hooks = RuntimeHooks::new()
            .with_session_compaction(true)
            .without_hard_input_limit()
            .with_extra_middleware(Arc::new(RecordingCompactionMiddleware {
                calls: mw_calls.clone(),
                marker: "mw",
            }));
        let options = env
            .options()
            .with_summarizer(Arc::new(StubCompactionSummarizer));
        let mut session = env.start(
            compact_host_config(10_000),
            "host-model",
            Some(provider),
            options,
            hooks,
        );
        seed_two_turns(session.store().as_ref(), session.session_id());

        let entry = session
            .compact_with_options_and_cancel(
                true,
                Some("focus on details".to_string()),
                CancellationToken::new(),
            )
            .await
            .unwrap()
            .expect("manual compaction entry");
        assert_eq!(mw_calls.load(Ordering::SeqCst), 1);
        match entry.kind {
            EntryKind::Compaction { summary, .. } => assert_eq!(summary, "mw:stub-summary"),
            other => panic!("expected compaction entry, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn custom_compaction_handler_runs_on_manual_threshold_and_overflow() {
    let env = HostEnv::new();
    let triggers = Arc::new(Mutex::new(Vec::new()));
    let instructions = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        loom_core::LoomError::context_overflow("too long"),
    )]]));
    let hooks = RuntimeHooks::new().with_compaction_handler(Arc::new(RecordingCompactionHandler {
        triggers: triggers.clone(),
        instructions: instructions.clone(),
    }));
    let mut session = env.start(
        compact_host_config(100),
        "host-model",
        Some(provider),
        env.options(),
        hooks,
    );

    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);

    let manual = session
        .compact_with_options_and_cancel(
            true,
            Some("keep ids".to_string()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(manual.is_none());

    let recorded = triggers.lock().unwrap();
    assert!(matches!(
        recorded[0],
        loom_core::CompactionTrigger::Threshold { .. }
    ));
    assert!(matches!(
        recorded[1],
        loom_core::CompactionTrigger::Overflow { attempt: 1 }
    ));
    assert_eq!(recorded[2], loom_core::CompactionTrigger::Manual);
    assert_eq!(
        instructions.lock().unwrap().as_slice(),
        &[None, None, Some("keep ids".to_string())]
    );
}

#[tokio::test]
async fn disabled_compaction_middleware_disables_threshold_compaction_in_runtime_session() {
    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let mut config = compact_host_config(1);
    config.disabled_middlewares = vec!["compaction".to_string()];
    let hooks = RuntimeHooks::new().with_session_compaction(true);
    let options = env
        .options()
        .with_summarizer(Arc::new(StubCompactionSummarizer));
    let mut session = env.start(config, "host-model", Some(provider), options, hooks);
    seed_two_turns(session.store().as_ref(), session.session_id());

    let mut events = Vec::new();
    let reason = session
        .run_turn("u3", CancellationToken::new(), &mut |event| {
            events.push(event.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::CompactionStart { .. })),
        "threshold compaction must not run when disabled: {events:?}"
    );
    assert!(
        !env.store
            .entries(session.session_id())
            .unwrap()
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
    );
}

#[tokio::test]
async fn dropping_runtime_session_releases_compaction_middlewares_without_arc_cycle() {
    let env = HostEnv::new();
    let mw_calls = Arc::new(AtomicUsize::new(0));
    let middleware = Arc::new(RecordingCompactionMiddleware {
        calls: mw_calls.clone(),
        marker: "weak-check",
    });
    let mw_weak = Arc::downgrade(&middleware);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let provider_weak = Arc::downgrade(&provider);
    let hooks = RuntimeHooks::new()
        .with_session_compaction(true)
        .with_extra_middleware(middleware);
    let options = env
        .options()
        .with_summarizer(Arc::new(StubCompactionSummarizer));
    let mut session = env.start(
        compact_host_config(10_000),
        "host-model",
        Some(provider),
        options,
        hooks,
    );
    seed_two_turns(session.store().as_ref(), session.session_id());

    let entry = session
        .compact_with_options_and_cancel(true, None, CancellationToken::new())
        .await
        .unwrap()
        .expect("compaction entry");
    assert_eq!(mw_calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        entry.kind,
        EntryKind::Compaction { ref summary, .. } if summary == "weak-check:stub-summary"
    ));

    drop(session);
    assert!(
        mw_weak.upgrade().is_none(),
        "compaction middleware must be dropped when RuntimeSession drops"
    );
    assert!(
        provider_weak.upgrade().is_none(),
        "provider must be dropped when RuntimeSession drops"
    );
}
