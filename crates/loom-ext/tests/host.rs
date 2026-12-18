use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use loom_ext::*;
use serde_json::{Value, json};

mod support;
use support::*;

fn direct_context(
    id: &str,
    generation: Generation,
    clock: Arc<GenerationClock>,
    requires: &[&str],
    host: &HostCapabilities,
) -> Result<ExtensionContext, LoomError> {
    let manifest = manifest_with_requires(id, requires);
    let grant = CapabilityGrant::from_manifest(&manifest, host)?;
    Ok(ExtensionContext::new(
        ExtensionId::new(id),
        generation,
        grant,
        clock,
    ))
}

#[test]
fn host_starts_at_generation_zero_with_empty_snapshot() {
    let host = ExtensionHost::default();
    assert_eq!(host.generation(), Generation::ZERO);
    assert_eq!(host.current().generation(), Generation::ZERO);
    assert!(host.current().tools().is_empty());
    assert!(host.current().errors().is_empty());
    assert!(host.is_current(Generation::ZERO));
    assert!(!host.is_current(Generation::new(1)));
}

#[test]
fn publish_swaps_snapshot_atomically_and_keeps_old_snapshots_readable() {
    let host = ExtensionHost::default();
    let old = host.current();
    let mut builder = host.begin_generation();
    assert_eq!(builder.generation(), Generation::new(1));
    assert!(host.is_current(Generation::new(1)));
    {
        let _api = builder.begin_extension("ext", manifest("ext")).unwrap();
    }
    let snapshot = builder.publish().unwrap();
    assert_eq!(snapshot.generation(), Generation::new(1));
    assert_eq!(host.generation(), Generation::new(1));
    assert!(Arc::ptr_eq(&host.current(), &snapshot));
    assert_eq!(old.generation(), Generation::ZERO);
    assert!(old.extensions().is_empty());

    // A stale snapshot cannot be published again.
    let stale = ExtensionSnapshot::empty(Generation::ZERO);
    let error = host.publish(stale).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("stale extension generation"));
}

#[test]
fn dropping_an_unfinished_builder_restores_the_previous_active_generation() {
    let host = ExtensionHost::default();
    let mut builder1 = host.begin_generation();
    let mut api = builder1
        .begin_extension("ext", manifest_with_requires("ext", &[TOOL_REGISTER]))
        .unwrap();
    let handle = api.register_tool(tool("echo")).unwrap();
    drop(api);
    let snapshot1 = builder1.publish().unwrap();
    assert_eq!(snapshot1.generation(), Generation::new(1));
    assert_eq!(host.generation(), Generation::new(1));

    {
        let builder2 = host.begin_generation();
        assert_eq!(builder2.generation(), Generation::new(2));
        assert!(!host.is_current(Generation::new(1)));
        assert!(host.is_current(Generation::new(2)));
        // Dropped without finishing: active returns to published generation 1.
    }
    assert!(host.is_current(Generation::new(1)));
    assert!(!host.is_current(Generation::new(2)));

    // The next generation starts after the restored published generation, and
    // handles from the older generation are rejected once it begins.
    let mut builder3 = host.begin_generation();
    assert_eq!(builder3.generation(), Generation::new(2));
    let error = builder3.unregister(handle).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("stale extension generation"));
    let snapshot2 = builder3.publish().unwrap();
    assert_eq!(snapshot2.generation(), Generation::new(2));
    assert!(snapshot2.tools().is_empty());
}

#[test]
fn unfinished_builder_drop_restores_previous_active_generation() {
    let host = ExtensionHost::default();
    {
        let _builder = host.begin_generation();
        assert!(host.is_current(Generation::new(1)));
    }
    assert!(host.is_current(Generation::ZERO));
    assert!(!host.is_current(Generation::new(1)));
}

#[test]
fn dropping_finished_unpublished_snapshot_restores_previous_active_generation() {
    let host = ExtensionHost::default();
    let builder = host.begin_generation();
    let snapshot = builder.finish();
    // The finished snapshot remains usable and current until dropped.
    assert!(host.is_current(Generation::new(1)));
    drop(snapshot);
    assert!(host.is_current(Generation::ZERO));
    assert!(!host.is_current(Generation::new(1)));
    // The abandoned generation number is not skipped.
    let next = host.begin_generation();
    assert_eq!(next.generation(), Generation::new(1));
}

#[test]
fn context_append_entry_checks_capability_sink_and_namespace() {
    let sink = MemorySink::new();
    let host = HostCapabilities::new();
    let clock = Arc::new(GenerationClock::new(Generation::new(1)));

    let mut context = direct_context(
        "ext",
        Generation::new(1),
        clock.clone(),
        &[SESSION_WRITE],
        &host,
    )
    .unwrap();
    // No sink yet.
    let error = context
        .append_entry("notes", json!({ "n": 1 }))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("no session entry sink"));

    context = context.with_entry_sink(sink.clone());
    let empty_namespace = context.append_entry("", json!({})).unwrap_err();
    assert_eq!(empty_namespace.kind, ErrorKind::InvalidRequest);

    let id = context.append_entry("notes", json!({ "n": 2 })).unwrap();
    assert_eq!(id, "entry-1");
    assert_eq!(
        sink.entries(),
        vec![("notes".to_string(), json!({ "n": 2 }))]
    );

    // Without session:write, even a fresh generation with a sink is denied.
    let denied = direct_context("ext", Generation::new(1), clock, &[TOOL_REGISTER], &host)
        .unwrap()
        .with_entry_sink(sink.clone());
    let error = denied.append_entry("notes", json!({})).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Permission);
    assert_eq!(sink.entries().len(), 1);
}

#[test]
fn stale_context_and_handle_writes_fail_after_generation_advance() {
    let sink = MemorySink::new();
    let host = ExtensionHost::default().with_entry_sink(sink.clone());
    let mut builder1 = host.begin_generation();
    let handle;
    {
        let mut api = builder1
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &[TOOL_REGISTER, SESSION_WRITE]),
            )
            .unwrap();
        handle = api.register_tool(tool("echo")).unwrap();
        api.append_entry("ns", json!({ "gen": 1 })).unwrap();
    }
    let snapshot1 = builder1.publish().unwrap();
    assert_eq!(snapshot1.tools().len(), 1);

    // Start generation 2 while keeping a handle from generation 1.
    let mut builder2 = host.begin_generation();
    assert_eq!(builder2.generation(), Generation::new(2));
    assert!(host.is_current(Generation::new(2)));
    assert!(!host.is_current(Generation::new(1)));

    // Old snapshot is still readable.
    assert_eq!(snapshot1.tools().len(), 1);
    assert_eq!(snapshot1.generation(), Generation::new(1));

    // Old handle cannot unregister.
    let error = builder2.unregister(handle.clone()).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("stale extension generation"),
        "{}",
        error.message
    );

    // A context created in generation 1 cannot write once generation 2 is active.
    let clock = Arc::new(GenerationClock::new(Generation::new(1)));
    let stale_context = direct_context(
        "ext",
        Generation::new(1),
        Arc::clone(&clock),
        &[SESSION_WRITE],
        &host.host_capabilities(),
    )
    .unwrap()
    .with_entry_sink(sink.clone());
    let _fresh_context = direct_context(
        "ext",
        Generation::new(2),
        Arc::clone(&clock),
        &[SESSION_WRITE],
        &host.host_capabilities(),
    )
    .unwrap()
    .with_entry_sink(sink.clone());
    // The standalone test clock is still at generation 1; advance it.
    let _gen2 = clock.begin_generation();
    // `begin_generation` gives 2: generation 1 is stale and generation 2 is active.
    let error = stale_context
        .append_entry("ns", json!({ "gen": 1 }))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("stale extension generation"));
    assert_eq!(sink.entries().len(), 1);

    let fresh = direct_context(
        "ext",
        Generation::new(2),
        clock,
        &[SESSION_WRITE],
        &host.host_capabilities(),
    )
    .unwrap()
    .with_entry_sink(sink);
    fresh.append_entry("ns", json!({ "gen": 2 })).unwrap();
}

#[test]
fn stale_api_registration_is_rejected_after_generation_advance() {
    let host = ExtensionHost::default();
    let mut builder1 = host.begin_generation();
    let mut api = builder1.begin_extension("ext", manifest("ext")).unwrap();
    api.register_tool(tool("first")).unwrap();
    // Starting another generation makes builder1's API stale.
    let _builder2 = host.begin_generation();
    let error = api.register_tool(tool("second")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("stale extension generation"));
    drop(api);
    let snapshot = builder1.finish();
    let names: Vec<_> = snapshot
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert_eq!(names, ["first"]);
}

#[test]
fn api_unregister_rejects_foreign_extension_handles() {
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    let mut api_a = builder
        .begin_extension("a", manifest_with_requires("a", &[TOOL_REGISTER]))
        .unwrap();
    let handle_a = api_a.register_tool(tool("a_tool")).unwrap();
    drop(api_a);
    let mut api_b = builder
        .begin_extension("b", manifest_with_requires("b", &[TOOL_REGISTER]))
        .unwrap();
    let error = api_b.unregister(handle_a).unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    let own = api_b.register_tool(tool("b_tool")).unwrap();
    api_b.unregister(own).unwrap();
    drop(api_b);
    let snapshot = builder.finish();
    let names: Vec<_> = snapshot
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert_eq!(names, ["a_tool"]);
}

#[test]
fn stale_api_cannot_unregister_with_a_current_generation_handle() {
    let host = ExtensionHost::default();
    let mut builder1 = host.begin_generation();
    let mut stale_api = builder1
        .begin_extension("ext", manifest_with_requires("ext", &[TOOL_REGISTER]))
        .unwrap();
    let handle = stale_api.register_tool(tool("stale_tool")).unwrap();
    let builder2 = host.begin_generation();
    let mut forged = handle;
    forged.generation = builder2.generation();
    let error = stale_api.unregister(forged).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("stale extension generation"),
        "{}",
        error.message
    );
    drop(stale_api);
    drop(builder2);
    let snapshot = builder1.finish();
    let names: Vec<_> = snapshot
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert_eq!(names, ["stale_tool"]);
}

#[test]
fn stale_extension_context_fails_setup_append_after_advance() {
    futures::executor::block_on(async {
        let sink = MemorySink::new();
        let host = ExtensionHost::default().with_entry_sink(sink.clone());
        let mut builder1 = host.begin_generation();
        let builder2 = host.begin_generation();
        // builder1's setup API now carries generation 1 while 2 is active.
        let api = builder1
            .begin_extension("ext", manifest_with_requires("ext", &[SESSION_WRITE]))
            .unwrap();
        let error = api.append_entry("ns", json!({ "late": true })).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(error.message.contains("stale extension generation"));
        assert!(sink.entries().is_empty());
        drop(api);
        let _ = builder2.finish();
    });
}

struct LifecycleExtension {
    label: &'static str,
    log: Arc<Mutex<Vec<String>>>,
    fail_start: bool,
    fail_shutdown: bool,
}

#[async_trait]
impl Extension for LifecycleExtension {
    async fn session_start(&mut self, ctx: &ExtensionContext) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:start:g{}", self.label, ctx.generation()));
        if self.fail_start {
            Err(LoomError::new(ErrorKind::Internal, "start failed"))
        } else {
            Ok(())
        }
    }

    async fn session_shutdown(
        &mut self,
        reason: SessionShutdownReason,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push(format!(
            "{}:shutdown:{reason:?}:g{}",
            self.label,
            ctx.generation()
        ));
        if self.fail_shutdown {
            Err(LoomError::new(ErrorKind::Internal, "shutdown failed"))
        } else {
            Ok(())
        }
    }
}

struct EventLoggingExtension {
    label: &'static str,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Extension for EventLoggingExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        api.on(
            EventKind::SessionStart,
            recording_handler(&format!("{}:handler", self.label), &self.log, false),
        )?;
        api.on(
            EventKind::SessionShutdown,
            recording_handler(&format!("{}:handler", self.label), &self.log, false),
        )?;
        Ok(())
    }
}

#[test]
fn session_start_and_shutdown_call_extensions_in_load_order_then_handlers() {
    futures::executor::block_on(async {
        let log = Arc::new(Mutex::new(Vec::new()));
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        builder
            .add_extension(
                "a",
                manifest("a"),
                LifecycleExtension {
                    label: "a",
                    log: Arc::clone(&log),
                    fail_start: false,
                    fail_shutdown: false,
                },
            )
            .await
            .unwrap();
        builder
            .add_extension(
                "b",
                manifest("b"),
                LifecycleExtension {
                    label: "b",
                    log: Arc::clone(&log),
                    fail_start: true,
                    fail_shutdown: true,
                },
            )
            .await
            .unwrap();
        builder
            .add_extension(
                "c",
                manifest("c"),
                EventLoggingExtension {
                    label: "c",
                    log: Arc::clone(&log),
                },
            )
            .await
            .unwrap();
        let snapshot = builder.publish().unwrap();

        snapshot
            .run_session_start(SessionStartReason::Initial)
            .await
            .unwrap();
        let entries = log.lock().unwrap().clone();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0], "a:start:g1");
        assert_eq!(entries[1], "b:start:g1");
        assert!(entries[2].starts_with("c:handler:session_start:c:g1"));

        log.lock().unwrap().clear();
        snapshot
            .run_session_shutdown(SessionShutdownReason::Reload)
            .await
            .unwrap();
        let entries = log.lock().unwrap().clone();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0], "a:shutdown:Reload:g1");
        assert_eq!(entries[1], "b:shutdown:Reload:g1");
        assert!(entries[2].starts_with("c:handler:session_shutdown:c:g1"));
    });
}

#[test]
fn event_handler_context_can_append_entries_with_session_write() {
    struct AppendHandler;

    #[async_trait]
    impl EventHandler for AppendHandler {
        async fn handle(
            &self,
            _event: &ExtensionEvent,
            ctx: &ExtensionContext,
        ) -> Result<(), LoomError> {
            ctx.append_entry("events", json!({ "ext": ctx.extension_id().as_str() }))?;
            Ok(())
        }
    }

    struct AppendExtension;

    #[async_trait]
    impl Extension for AppendExtension {
        async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
            api.on(EventKind::TurnStart, Arc::new(AppendHandler))?;
            Ok(())
        }
    }

    futures::executor::block_on(async {
        let sink = MemorySink::new();
        let host = ExtensionHost::default().with_entry_sink(sink.clone());
        let mut builder = host.begin_generation();
        builder
            .add_extension(
                "ext",
                manifest_with_requires("ext", &[EVENT_SUBSCRIBE, SESSION_WRITE]),
                AppendExtension,
            )
            .await
            .unwrap();
        let snapshot = builder.finish();
        snapshot
            .notify_event(&ExtensionEvent::TurnStart { turn: 1 })
            .await
            .unwrap();
        assert_eq!(
            sink.entries(),
            vec![("events".to_string(), json!({ "ext": "ext" }))]
        );
    });
}

#[test]
fn set_host_capabilities_updates_getter_and_builder() {
    let host = ExtensionHost::new(HostCapabilities::standard());
    assert!(!host.host_capabilities().supports("mode:plan"));
    let updated = HostCapabilities::standard().with_modes(["plan"]);
    host.set_host_capabilities(updated.clone());
    assert!(host.host_capabilities().supports("mode:plan"));
    let mut builder = host.begin_generation();
    assert!(builder.host_capabilities().supports("mode:plan"));
    let _api = builder
        .begin_extension("planned", manifest_with_requires("planned", &["mode:plan"]))
        .unwrap();
}

#[test]
fn record_error_and_empty_snapshot_helpers() {
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    builder.record_error(ExtensionError::new("discovery failed"));
    builder.record_error(ExtensionError::for_extension("ext", "setup failed"));
    let snapshot = builder.finish();
    let errors = snapshot.errors();
    assert_eq!(errors.len(), 2);
    assert_eq!(errors[0].extension_id, None);
    assert_eq!(errors[0].to_string(), "discovery failed");
    assert_eq!(errors[1].extension_id, Some(ExtensionId::new("ext")));

    let empty = ExtensionSnapshot::empty(Generation::new(7));
    assert_eq!(empty.generation(), Generation::new(7));
    assert!(empty.extensions().is_empty());
    assert!(empty.tools().is_empty());
    assert!(empty.commands().is_empty());
    assert!(empty.providers().is_empty());
    assert!(empty.hooks().is_empty());
    assert!(empty.middlewares().is_empty());
    assert!(empty.skills().is_empty());
    assert!(empty.templates().is_empty());
    assert!(empty.errors().is_empty());
}

#[test]
fn event_kinds_have_snake_case_names_and_serde_tags() {
    assert_eq!(EventKind::SessionStart.as_str(), "session_start");
    assert_eq!(EventKind::SessionShutdown.as_str(), "session_shutdown");
    assert_eq!(EventKind::AgentStart.as_str(), "agent_start");
    assert_eq!(EventKind::AgentEnd.as_str(), "agent_end");
    assert_eq!(EventKind::TurnStart.as_str(), "turn_start");
    assert_eq!(EventKind::TurnEnd.as_str(), "turn_end");
    assert_eq!(EventKind::ModelCallStart.as_str(), "model_call_start");
    assert_eq!(EventKind::ModelCallEnd.as_str(), "model_call_end");
    assert_eq!(EventKind::ToolCallStart.as_str(), "tool_call_start");
    assert_eq!(EventKind::ToolCallEnd.as_str(), "tool_call_end");
    assert_eq!(EventKind::SystemPrompt.as_str(), "system_prompt");
    assert_eq!(EventKind::Custom.as_str(), "custom");
    assert_eq!(EventKind::AgentSettled.as_str(), "agent_settled");
    assert_eq!(
        EventKind::ExtensionInputResult.as_str(),
        "extension_input_result"
    );
    assert_eq!(EventKind::ModelComplete.as_str(), "model_complete");
    assert_eq!(EventKind::ALL.len(), 15);
    for kind in EventKind::ALL {
        assert_eq!(EventKind::parse(kind.as_str()), Some(kind));
        assert_eq!(kind.to_string(), kind.as_str());
    }
    assert_eq!(EventKind::parse("unknown"), None);

    let custom = ExtensionEvent::Custom {
        name: "hello".to_string(),
        payload: json!({ "value": 1 }),
    };
    assert_eq!(custom.kind(), EventKind::Custom);
    let value: Value = serde_json::to_value(&custom).unwrap();
    assert_eq!(value["type"], "custom");
    let decoded: ExtensionEvent = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, custom);

    assert_eq!(
        ExtensionEvent::SessionStart {
            reason: SessionStartReason::Reload,
            session_id: None,
            scope: None,
        }
        .kind(),
        EventKind::SessionStart
    );
    assert_eq!(
        ExtensionEvent::SessionShutdown {
            reason: SessionShutdownReason::Error
        }
        .kind(),
        EventKind::SessionShutdown
    );
    assert_eq!(
        ExtensionEvent::TurnEnd { turn: 2 }.kind(),
        EventKind::TurnEnd
    );
    assert_eq!(
        ExtensionEvent::SystemPrompt {
            prompt: "p".to_string()
        }
        .kind(),
        EventKind::SystemPrompt
    );
}

#[test]
fn generation_and_session_enums_serde_and_display() {
    assert_eq!(Generation::new(3).to_string(), "3");
    assert_eq!(Generation::from(4).get(), 4);
    assert!(Generation::new(1) < Generation::new(2));
    assert_eq!(serde_json::to_string(&Generation::new(5)).unwrap(), "5");
    assert_eq!(
        serde_json::to_string(&SessionStartReason::Initial).unwrap(),
        "\"initial\""
    );
    assert_eq!(
        serde_json::to_string(&SessionShutdownReason::Error).unwrap(),
        "\"error\""
    );
    assert_eq!(
        serde_json::from_str::<SessionShutdownReason>("\"reload\"").unwrap(),
        SessionShutdownReason::Reload
    );
}
