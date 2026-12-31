use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_coding_agent::config::{
    CompactionSettings, Config, ModelOverride, ResolvedModel, build_catalog, resolve_model_with_env,
};
use loom_coding_agent::host::{CodingHostAssembly, CodingHostOptions};
use loom_coding_agent::session::SessionOptions;
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, Hook, HookEvent, HookPoint, LoomError, Message,
    Middleware, MiddlewareContext, MiddlewarePoint, ModelEvent, Next,
};
use loom_ext::abi::{
    AbiManifest, CONTEXT_READ, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin,
    HOOK_REGISTER, HookContribution, HostServiceRouter, MIDDLEWARE_REGISTER, NamedMiddleware,
    parse_abi_manifest_toml,
};
use loom_ext_host::static_adapter::NATIVE_RUNTIME_KIND;
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_runtime::extensions::{
    ExtensionHostSpec, ExtensionSourceContext, ExtensionSourceOutput, RuntimeExtensionSource,
};
use loom_session::{EntryKind, SessionStore, Summarizer};
use loom_subagent::{ChildRunSpec, ChildSessionMode, ChildSessionSpec};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};

struct StaticClaimHook {
    label: String,
    calls: Arc<AtomicUsize>,
    trace: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for StaticClaimHook {
    async fn compact_summary(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.trace
            .lock()
            .unwrap()
            .push(format!("hook:{}", self.label));
        Ok(Some(self.label.clone()))
    }
}

struct FailingCompactSummaryHook {
    calls: Arc<AtomicUsize>,
    trace: Arc<Mutex<Vec<String>>>,
    events: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for FailingCompactSummaryHook {
    async fn compact_summary(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.trace.lock().unwrap().push("hook:fail".to_string());
        Err(LoomError::new(
            ErrorKind::Internal,
            "summary hook failure for quarantine",
        ))
    }

    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        if matches!(event, HookEvent::CompactAfter { .. }) {
            self.events
                .lock()
                .unwrap()
                .push("event:compact_after".to_string());
        }
        Ok(())
    }
}

struct WrappingCompactionMiddleware {
    label: String,
    trace: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Middleware for WrappingCompactionMiddleware {
    fn name(&self) -> &str {
        &self.label
    }

    async fn compaction(
        &self,
        _ctx: &MiddlewareContext<'_>,
        messages: Vec<Message>,
        next: Next<Vec<Message>, Result<String, LoomError>>,
    ) -> Result<String, LoomError> {
        self.trace
            .lock()
            .unwrap()
            .push(format!("{}:enter", self.label));
        let summary = next.call(messages).await??;
        self.trace
            .lock()
            .unwrap()
            .push(format!("{}:exit", self.label));
        Ok(format!("[{}:{summary}]", self.label))
    }
}

struct CountingSummarizer {
    calls: Arc<AtomicUsize>,
    text: String,
}

#[async_trait]
impl Summarizer for CountingSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.text.clone())
    }
}

struct CompactionExt {
    id: String,
    hook: Arc<dyn Hook>,
    middleware: Arc<dyn Middleware>,
}

#[async_trait]
impl NativeExtension for CompactionExt {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        let toml = format!(
            "name = \"{}\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"{NATIVE_RUNTIME_KIND}\"\nrequires = [\"{HOOK_REGISTER}\", \"{MIDDLEWARE_REGISTER}\", \"{CONTEXT_READ}\"]\n",
            self.id
        );
        parse_abi_manifest_toml(&toml).unwrap()
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contribution = ExtensionContribution::new(self.id(), self.origin());
        contribution.hooks.push(HookContribution::new(
            Arc::clone(&self.hook),
            loom_core::HookRegistration::new(format!("{}:hook", self.id)),
            [HookPoint::CompactSummary, HookPoint::CompactAfter],
        ));
        contribution.middlewares.push(NamedMiddleware::for_points(
            format!("{}:mw", self.id),
            [MiddlewarePoint::Compaction],
            Arc::clone(&self.middleware),
        ));
        Ok(contribution)
    }
}

struct SwappableSource {
    specs: Mutex<Vec<ExtensionLoadSpec>>,
}

#[async_trait]
impl RuntimeExtensionSource for SwappableSource {
    async fn discover(
        &self,
        _ctx: &ExtensionSourceContext,
    ) -> Result<ExtensionSourceOutput, LoomError> {
        Ok(ExtensionSourceOutput::new(
            self.specs.lock().unwrap().clone(),
        ))
    }
}

fn two_model_config(context_window: usize) -> (Config, ResolvedModel) {
    let mut config = Config {
        model: Some("model-a".to_string()),
        provider: Some("openai".to_string()),
        compaction: Some(CompactionSettings {
            reserve_ratio: Some(0.0),
            keep_turns: Some(1),
            keep_recent_tokens: None,
        }),
        ..Config::default()
    };
    for name in ["model-a", "model-b"] {
        config.models.insert(
            name.to_string(),
            ModelOverride {
                provider: Some("openai".to_string()),
                context_window: Some(context_window),
                max_output_tokens: Some(context_window.min(128)),
                ..Default::default()
            },
        );
    }
    let catalog = build_catalog(&config);
    let resolved = resolve_model_with_env(&config, &catalog, &|_| None).unwrap();
    (config, resolved)
}

fn seed_turns(store: &dyn SessionStore, session_id: &str, tag: &str) {
    for msg in [
        Message::user(format!("{tag} u1")),
        Message::assistant_text(format!("{tag} a1")),
        Message::user(format!("{tag} u2")),
        Message::assistant_text(format!("{tag} a2")),
    ] {
        store
            .append(session_id, EntryKind::Message { message: msg })
            .unwrap();
    }
}

fn summary_of(entry: &loom_session::SessionEntry) -> &str {
    match &entry.kind {
        EntryKind::Compaction { summary, .. } => summary.as_str(),
        other => panic!("expected EntryKind::Compaction, got {other:?}"),
    }
}

#[tokio::test]
async fn coding_host_session_syncs_hook_registry_across_reload_model_switch_reset_and_switch() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let trace = Arc::new(Mutex::new(Vec::new()));
    let gen1_calls = Arc::new(AtomicUsize::new(0));
    let gen2_calls = Arc::new(AtomicUsize::new(0));
    let llm_calls = Arc::new(AtomicUsize::new(0));

    let ext1 = Arc::new(CompactionExt {
        id: "compact-ext-v1".to_string(),
        hook: Arc::new(StaticClaimHook {
            label: "gen1-claimed".to_string(),
            calls: Arc::clone(&gen1_calls),
            trace: Arc::clone(&trace),
        }),
        middleware: Arc::new(WrappingCompactionMiddleware {
            label: "mw1".to_string(),
            trace: Arc::clone(&trace),
        }),
    });
    let ext2 = Arc::new(CompactionExt {
        id: "compact-ext-v2".to_string(),
        hook: Arc::new(StaticClaimHook {
            label: "gen2-claimed".to_string(),
            calls: Arc::clone(&gen2_calls),
            trace: Arc::clone(&trace),
        }),
        middleware: Arc::new(WrappingCompactionMiddleware {
            label: "mw2".to_string(),
            trace: Arc::clone(&trace),
        }),
    });
    let adapter = Arc::new(
        StaticRustAdapter::new()
            .with_extension(ext1)
            .with_extension(ext2),
    );
    let all_specs = adapter.extension_specs();
    let spec1 = all_specs
        .iter()
        .find(|s| s.id == "compact-ext-v1")
        .unwrap()
        .clone();
    let spec2 = all_specs
        .iter()
        .find(|s| s.id == "compact-ext-v2")
        .unwrap()
        .clone();
    let source = Arc::new(SwappableSource {
        specs: Mutex::new(vec![spec1]),
    });
    let host_spec = ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(source.clone());

    let (config, resolved) = two_model_config(4096);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let options = CodingHostOptions::from_session(
        SessionOptions::new()
            .with_session_store(store.clone())
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .with_extension_host_spec(host_spec)
            .with_summarizer(Arc::new(CountingSummarizer {
                calls: Arc::clone(&llm_calls),
                text: "unused-llm".to_string(),
            })),
    );
    let mut prepared =
        CodingHostAssembly::new(dir.path(), config, resolved, Some(provider), options)
            .prepare()
            .unwrap();
    // Disable disk-only fingerprint gating so in-memory `SwappableSource` is
    // re-discovered on `try_reload_extensions()`.
    prepared.hooks.lifecycle.extension_load_policy = None;
    let mut session = prepared.start().unwrap();
    let first_id = session.session_id().to_string();

    // 1. Initial generation uses gen1 hook inside mw1.
    seed_turns(session.store().as_ref(), &first_id, "initial");
    let e1 = session.compact(true).await.unwrap().expect("gen1 compact");
    assert_eq!(summary_of(&e1), "[mw1:gen1-claimed]");
    assert_eq!(gen1_calls.load(Ordering::SeqCst), 1);
    assert_eq!(gen2_calls.load(Ordering::SeqCst), 0);

    // 2. Extension reload updates CodingHostState::hook_registry() to gen2 inside mw2.
    *source.specs.lock().unwrap() = vec![spec2];
    assert!(session.try_reload_extensions().unwrap());
    seed_turns(session.store().as_ref(), &first_id, "reloaded");
    let e2 = session.compact(true).await.unwrap().expect("gen2 compact");
    assert_eq!(summary_of(&e2), "[mw2:gen2-claimed]");
    assert_eq!(gen1_calls.load(Ordering::SeqCst), 1);
    assert_eq!(gen2_calls.load(Ordering::SeqCst), 1);

    // 3. switch_model preserves live hook_registry() on the reloaded generation.
    session.switch_model("model-b").unwrap();
    seed_turns(session.store().as_ref(), &first_id, "switched-model");
    let e3 = session
        .compact(true)
        .await
        .unwrap()
        .expect("post-model-switch compact");
    assert_eq!(summary_of(&e3), "[mw2:gen2-claimed]");
    assert_eq!(gen2_calls.load(Ordering::SeqCst), 2);

    // 4. reset_to_new_session preserves live hook_registry() on the new session.
    let second_id = session.reset_to_new_session().unwrap();
    assert_ne!(second_id, first_id);
    seed_turns(session.store().as_ref(), &second_id, "reset");
    let e4 = session
        .compact(true)
        .await
        .unwrap()
        .expect("post-reset compact");
    assert_eq!(summary_of(&e4), "[mw2:gen2-claimed]");
    assert_eq!(gen2_calls.load(Ordering::SeqCst), 3);

    // 5. switch_session back to first_id preserves live hook_registry().
    session.switch_session(&first_id).await.unwrap();
    seed_turns(session.store().as_ref(), &first_id, "switched-back");
    let e5 = session
        .compact(true)
        .await
        .unwrap()
        .expect("post-switch-session compact");
    assert_eq!(summary_of(&e5), "[mw2:gen2-claimed]");
    assert_eq!(gen2_calls.load(Ordering::SeqCst), 4);
    assert_eq!(llm_calls.load(Ordering::SeqCst), 0);
    session.shutdown();
}

#[tokio::test]
async fn subagent_child_compaction_runs_compact_summary_in_middleware_onion_and_quarantines_failures()
 {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let trace = Arc::new(Mutex::new(Vec::new()));
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let llm_calls = Arc::new(AtomicUsize::new(0));

    let ext = Arc::new(CompactionExt {
        id: "child-compact-ext".to_string(),
        hook: Arc::new(StaticClaimHook {
            label: "child-claimed".to_string(),
            calls: Arc::clone(&hook_calls),
            trace: Arc::clone(&trace),
        }),
        middleware: Arc::new(WrappingCompactionMiddleware {
            label: "child-mw".to_string(),
            trace: Arc::clone(&trace),
        }),
    });
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let specs = adapter.extension_specs();
    let host_spec = ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(Arc::new(
            loom_runtime::extensions::InMemoryRuntimeSource::new(specs),
        ));

    // Tiny context window forces proactive threshold compaction in the child once
    // prior turns exist on the resumed child session.
    let (config, resolved) = two_model_config(64);
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("child completed after compaction"),
    )]]));
    let options = CodingHostOptions::from_session(
        SessionOptions::new()
            .with_session_store(store.clone())
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .with_extension_host_spec(host_spec)
            .with_summarizer(Arc::new(CountingSummarizer {
                calls: Arc::clone(&llm_calls),
                text: "unused-child-llm".to_string(),
            })),
    );
    let mut session = CodingHostAssembly::new(
        dir.path(),
        config,
        resolved,
        Some(provider.clone()),
        options,
    )
    .prepare()
    .unwrap()
    .start()
    .unwrap();

    let subagent_host = session.state().subagent().clone();
    let definition = subagent_host.resolve_definition("general-purpose").unwrap();
    let spec = ChildSessionSpec::new(session.session_id().to_string(), ChildSessionMode::Fresh)
        .with_definition(definition.clone());
    let child_handle = subagent_host
        .spawn_child_with_worktree(spec, false)
        .await
        .unwrap();
    let child_id = child_handle.child_session_id.clone();

    // Seed two prior turns on the child session so resuming it triggers threshold compaction.
    seed_turns(session.store().as_ref(), &child_id, "child-prior");

    let run_spec = ChildRunSpec::new(
        child_id.clone(),
        definition,
        1,
        "continue child work",
        4,
        None,
    );
    subagent_host
        .resume_child_with_worktree(&run_spec, CancellationToken::new(), None)
        .await
        .unwrap();

    assert_eq!(
        *trace.lock().unwrap(),
        vec!["child-mw:enter", "hook:child-claimed", "child-mw:exit"]
    );
    assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
    assert_eq!(llm_calls.load(Ordering::SeqCst), 0);

    let child_session = store.load(&child_id).unwrap();
    let persisted_summary = child_session
        .current_path()
        .unwrap()
        .into_iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::Compaction { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .expect("child compaction entry must be persisted");
    assert_eq!(persisted_summary, "[child-mw:child-claimed]");

    let sent = &provider.requests()[0].messages;
    assert!(sent.iter().any(|m| m.content.iter().any(|b| matches!(
        b,
        ContentBlock::Text { text } if text.contains("[child-mw:child-claimed]")
    ))));
    session.shutdown();

    // Second child run with a failing compact.summary hook: 3 consecutive failures
    // quarantine the hook on compact.summary while falling back to the LLM summarizer
    // inside the middleware onion, and the 4th compaction skips the quarantined hook.
    let q_store = Arc::new(MemorySessionStore::new());
    let q_trace = Arc::new(Mutex::new(Vec::new()));
    let q_events = Arc::new(Mutex::new(Vec::new()));
    let q_hook_calls = Arc::new(AtomicUsize::new(0));
    let q_llm_calls = Arc::new(AtomicUsize::new(0));
    let q_ext = Arc::new(CompactionExt {
        id: "child-quarantine-ext".to_string(),
        hook: Arc::new(FailingCompactSummaryHook {
            calls: Arc::clone(&q_hook_calls),
            trace: Arc::clone(&q_trace),
            events: Arc::clone(&q_events),
        }),
        middleware: Arc::new(WrappingCompactionMiddleware {
            label: "q-mw".to_string(),
            trace: Arc::clone(&q_trace),
        }),
    });
    let q_adapter = Arc::new(StaticRustAdapter::new().with_extension(q_ext));
    let q_specs = q_adapter.extension_specs();
    let q_host_spec = ExtensionHostSpec::new()
        .with_adapter(q_adapter)
        .with_source(Arc::new(
            loom_runtime::extensions::InMemoryRuntimeSource::new(q_specs),
        ));
    let (mut q_config, q_resolved) = two_model_config(100_000);
    // Use keep_recent_tokens = 1 so repeated overflow compactions within a
    // single child run can split multi-step turns and hit the 3-strike
    // quarantine threshold on `compact.summary`.
    q_config.compaction = Some(CompactionSettings {
        reserve_ratio: Some(0.0),
        keep_turns: Some(1),
        keep_recent_tokens: Some(1),
    });
    let q_provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: overflow -> compact #1 (strike 1), then call read tool to continue loop.
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::ContextOverflow,
            "overflow 1",
        ))],
        vec![ModelEvent::Message(Message::new(
            loom_core::Role::Assistant,
            vec![ContentBlock::tool_call(
                "c1",
                "read",
                serde_json::json!({"path": "missing_1"}),
            )],
        ))],
        // Turn 2: overflow -> compact #2 (split turn: strike 2 + strike 3 -> QUARANTINED), then call read tool.
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::ContextOverflow,
            "overflow 2",
        ))],
        vec![ModelEvent::Message(Message::new(
            loom_core::Role::Assistant,
            vec![ContentBlock::tool_call(
                "c2",
                "read",
                serde_json::json!({"path": "missing_2"}),
            )],
        ))],
        // Turn 3: overflow -> compact #3 (quarantined: hook skipped, LLM fallback runs), then finish.
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::ContextOverflow,
            "overflow 3",
        ))],
        vec![ModelEvent::Message(Message::assistant_text("q done"))],
    ]));
    let q_options = CodingHostOptions::from_session(
        SessionOptions::new()
            .with_session_store(q_store.clone())
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .with_extension_host_spec(q_host_spec)
            .with_summarizer(Arc::new(CountingSummarizer {
                calls: Arc::clone(&q_llm_calls),
                text: "q-llm-fallback".to_string(),
            })),
    );
    let mut q_session = CodingHostAssembly::new(
        dir.path(),
        q_config,
        q_resolved,
        Some(q_provider),
        q_options,
    )
    .prepare()
    .unwrap()
    .start()
    .unwrap();
    let q_subagent = q_session.state().subagent().clone();
    let q_def = q_subagent.resolve_definition("general-purpose").unwrap();
    let q_spec = ChildSessionSpec::new(q_session.session_id().to_string(), ChildSessionMode::Fresh)
        .with_definition(q_def.clone());
    let q_child = q_subagent
        .spawn_child_with_worktree(q_spec, false)
        .await
        .unwrap();
    seed_turns(
        q_session.store().as_ref(),
        &q_child.child_session_id,
        "q-prior",
    );
    let q_run_spec = ChildRunSpec::new(
        q_child.child_session_id.clone(),
        q_def,
        1,
        "trigger overflow quarantine",
        8,
        None,
    );
    q_subagent
        .resume_child_with_worktree(&q_run_spec, CancellationToken::new(), None)
        .await
        .unwrap();

    // Strikes 1..=3 called the hook and fell back to LLM inside q-mw; compact #3 skipped the quarantined hook.
    assert_eq!(q_hook_calls.load(Ordering::SeqCst), 3);
    assert_eq!(q_llm_calls.load(Ordering::SeqCst), 4);
    assert_eq!(q_events.lock().unwrap().len(), 3);
    q_session.shutdown();
}
