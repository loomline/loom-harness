use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{ErrorKind, HookEvent, LoomError};
use loom_ext::*;
use serde_json::json;

mod support;
use support::*;

fn extension_value(name: &str) -> ExtensionValue {
    ExtensionValue::new(
        "demo",
        name,
        json!({ "name": name, "description": format!("definition {name}") }),
    )
}

fn requires_without(token: &str) -> Vec<&'static str> {
    STANDARD_CAPABILITIES
        .iter()
        .copied()
        .filter(|candidate| *candidate != token)
        .collect()
}

struct FullExtension;

#[async_trait]
impl Extension for FullExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        api.register_tool(tool("echo"))?;
        api.register_command(RegisteredCommand::new(
            "greet",
            "Greet someone",
            Arc::new(EchoCommand {
                prefix: "hi".to_string(),
            }),
        ))?;
        api.register_provider(provider("mock"))?;
        api.register_hook(recording_hook("hook", &Arc::new(Mutex::new(Vec::new()))))?;
        api.register_middleware(recording_middleware("mw"))?;
        api.register_skill(RegisteredSkill::new("skill", "a skill", "do it"))?;
        api.register_template(RegisteredTemplate::new("tpl", "a template", "hello $1"))?;
        api.register_extension_value(SUBAGENT_REGISTER, extension_value("worker"))?;
        api.on(
            EventKind::AgentStart,
            recording_handler("handler", &Arc::new(Mutex::new(Vec::new())), false),
        )?;
        Ok(())
    }
}

#[test]
fn extension_setup_registers_all_surfaces() {
    futures::executor::block_on(async {
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        assert_eq!(builder.generation(), Generation::new(1));
        builder
            .add_extension("full", manifest("full"), FullExtension)
            .await
            .unwrap();
        let snapshot = builder.publish().unwrap();

        assert_eq!(snapshot.generation(), Generation::new(1));
        assert_eq!(host.generation(), Generation::new(1));
        assert!(Arc::ptr_eq(&host.current(), &snapshot));
        let info = snapshot.extension(&ExtensionId::new("full")).unwrap();
        assert_eq!(info.id, ExtensionId::new("full"));
        assert_eq!(info.name, "full");
        assert_eq!(info.version, "1.0.0");
        assert_eq!(info.generation, Generation::new(1));
        assert_eq!(snapshot.extensions().len(), 1);

        let tools = snapshot.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "echo");
        assert_eq!(snapshot.commands().len(), 1);
        assert_eq!(snapshot.find_command("greet").unwrap().name, "greet");
        assert_eq!(
            snapshot.command_infos(),
            vec![CommandInfo {
                name: "greet".to_string(),
                description: "Greet someone".to_string(),
            }]
        );
        assert_eq!(
            snapshot.run_command("greet", "bob").await.unwrap(),
            Some("hi:bob".to_string())
        );
        assert_eq!(snapshot.run_command("missing", "x").await.unwrap(), None);
        let providers = snapshot.providers();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].0, "mock");
        assert_eq!(providers[0].1.name(), "mock");
        assert_eq!(snapshot.hooks().len(), 1);
        assert_eq!(snapshot.middlewares().len(), 1);
        assert_eq!(snapshot.skills().len(), 1);
        assert_eq!(snapshot.skills()[0].name, "skill");
        assert_eq!(snapshot.templates().len(), 1);
        assert_eq!(snapshot.templates()[0].template, "hello $1");
        let values = snapshot.extension_values();
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].kind, "demo");
        assert_eq!(values[0].name, "worker");
        assert_eq!(values[0].value["description"], "definition worker");
        assert_eq!(snapshot.event_handlers(EventKind::AgentStart).len(), 1);
        assert!(snapshot.errors().is_empty());
    });
}

#[test]
fn missing_operation_capabilities_reject_without_registering() {
    // register_tool
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &requires_without(TOOL_REGISTER)),
            )
            .unwrap();
        let error = api.register_tool(tool("echo")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
        assert!(error.message.contains(TOOL_REGISTER));
    }
    let snapshot = builder.finish();
    assert!(snapshot.tools().is_empty());

    // register_command
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &requires_without(COMMAND_REGISTER)),
            )
            .unwrap();
        let error = api
            .register_command(RegisteredCommand::new(
                "cmd",
                "desc",
                Arc::new(EchoCommand {
                    prefix: "p".to_string(),
                }),
            ))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
    }
    assert!(builder.finish().commands().is_empty());

    // register_provider
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &requires_without(PROVIDER_REGISTER)),
            )
            .unwrap();
        let error = api.register_provider(provider("mock")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
    }
    assert!(builder.finish().providers().is_empty());

    // register_hook
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &requires_without(HOOK_REGISTER)),
            )
            .unwrap();
        let error = api
            .register_hook(recording_hook("h", &Arc::new(Mutex::new(Vec::new()))))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
    }
    assert!(builder.finish().hooks().is_empty());

    // register_middleware
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &requires_without(MIDDLEWARE_REGISTER)),
            )
            .unwrap();
        let error = api
            .register_middleware(recording_middleware("mw"))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
    }
    assert!(builder.finish().middlewares().is_empty());

    // register_skill
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &requires_without(SKILL_REGISTER)),
            )
            .unwrap();
        let error = api
            .register_skill(RegisteredSkill::new("s", "d", "i"))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
    }
    assert!(builder.finish().skills().is_empty());

    // register_template
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &requires_without(TEMPLATE_REGISTER)),
            )
            .unwrap();
        let error = api
            .register_template(RegisteredTemplate::new("t", "d", "body"))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
    }
    assert!(builder.finish().templates().is_empty());

    // register_extension_value
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &requires_without(SUBAGENT_REGISTER)),
            )
            .unwrap();
        let error = api
            .register_extension_value(SUBAGENT_REGISTER, extension_value("worker"))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
        assert!(error.message.contains(SUBAGENT_REGISTER));
    }
    assert!(builder.finish().extension_values().is_empty());

    // on (event subscribe)
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &requires_without(EVENT_SUBSCRIBE)),
            )
            .unwrap();
        let error = api
            .on(
                EventKind::AgentStart,
                recording_handler("h", &Arc::new(Mutex::new(Vec::new())), false),
            )
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
    }
    let snapshot = builder.finish();
    assert!(snapshot.event_handlers(EventKind::AgentStart).is_empty());
}

#[test]
fn missing_session_write_rejects_append_entry() {
    let sink = MemorySink::new();
    let host = ExtensionHost::new(HostCapabilities::new()).with_entry_sink(sink.clone());
    let mut builder = host.begin_generation();
    {
        let api = builder
            .begin_extension("ext", manifest_with_requires("ext", &[TOOL_REGISTER]))
            .unwrap();
        let error = api
            .append_entry("notes", json!({ "text": "hi" }))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
        assert!(error.message.contains(SESSION_WRITE));
    }
    builder.finish();
    assert!(sink.entries().is_empty());
}

struct FailingExtension;

#[async_trait]
impl Extension for FailingExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        api.register_tool(tool("x"))?;
        Err(LoomError::new(ErrorKind::Internal, "setup boom"))
    }
}

struct SingleToolExtension {
    name: &'static str,
}

#[async_trait]
impl Extension for SingleToolExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        api.register_tool(tool(self.name))?;
        Ok(())
    }
}

struct NoopExtension;

#[async_trait]
impl Extension for NoopExtension {}

#[test]
fn setup_failure_rolls_back_registrations_and_overrides() {
    futures::executor::block_on(async {
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        builder
            .add_extension("a", manifest("a"), SingleToolExtension { name: "x" })
            .await
            .unwrap();
        let error = builder
            .add_extension("b", manifest("b"), FailingExtension)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert_eq!(error.message, "setup boom");

        let snapshot = builder.finish();
        let tools = snapshot.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "x");
        assert_eq!(snapshot.extensions().len(), 1);
        assert_eq!(snapshot.extensions()[0].id, ExtensionId::new("a"));
        assert!(snapshot.errors().is_empty());
    });
}

#[test]
fn contained_setup_errors_are_recorded_and_skipped() {
    futures::executor::block_on(async {
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        assert!(
            builder
                .add_extension_contained("a", manifest("a"), NoopExtension)
                .await
        );
        assert!(
            !builder
                .add_extension_contained("b", manifest("b"), FailingExtension)
                .await
        );
        assert!(
            builder
                .add_extension_contained("c", manifest("c"), SingleToolExtension { name: "after" },)
                .await
        );
        let snapshot = builder.finish();
        assert_eq!(snapshot.tools().len(), 1);
        assert_eq!(snapshot.tools()[0].name(), "after");
        let ids: Vec<_> = snapshot
            .extensions()
            .into_iter()
            .map(|info| info.id.to_string())
            .collect();
        assert_eq!(ids, ["a", "c"]);
        let errors = snapshot.errors();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].extension_id, Some(ExtensionId::new("b")));
        assert!(errors[0].message.contains("setup boom"));
        assert!(errors[0].to_string().contains("extension `b`"));
    });
}

#[test]
fn load_checks_missing_requirement_api_version_and_manifest() {
    futures::executor::block_on(async {
        let host = ExtensionHost::new(HostCapabilities::new().with_features(["present"]));
        let mut builder = host.begin_generation();
        let error = builder
            .add_extension(
                "missing",
                manifest_with_requires("missing", &[SESSION_WRITE, "feature:missing"]),
                NoopExtension,
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(
            error
                .message
                .contains("missing requirement: feature:missing"),
            "{}",
            error.message
        );

        let mut incompatible = manifest("incompatible");
        incompatible.api_version = Some(">=2,<3".to_string());
        let error = builder
            .add_extension("incompatible", incompatible, NoopExtension)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("host provides 1"));

        let mut invalid = manifest("invalid");
        invalid.entry = "../escape.lua".to_string();
        let error = builder
            .add_extension("invalid", invalid, NoopExtension)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);

        let snapshot = builder.finish();
        assert!(snapshot.extensions().is_empty());
        assert!(snapshot.errors().is_empty());
    });
}

#[test]
fn contained_manifest_errors_are_recorded() {
    futures::executor::block_on(async {
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        let mut incompatible = manifest("bad");
        incompatible.api_version = Some(">5".to_string());
        assert!(
            !builder
                .add_extension_contained("bad", incompatible, NoopExtension)
                .await
        );
        let snapshot = builder.finish();
        assert_eq!(snapshot.errors().len(), 1);
        assert!(snapshot.errors()[0].message.contains("extension API"));
        assert_eq!(snapshot.extensions().len(), 0);
    });
}

#[test]
fn duplicate_extension_ids_and_empty_ids_are_rejected() {
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let _api = builder.begin_extension("same", manifest("same")).unwrap();
    }
    let error = builder
        .begin_extension("same", manifest("same"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("duplicate extension id"));

    let error = builder.begin_extension("", manifest("empty")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("must not be empty"));

    let snapshot = builder.finish();
    assert_eq!(snapshot.extensions().len(), 1);
}

#[test]
fn begin_extension_registers_directly() {
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension("direct", manifest("direct"))
            .unwrap();
        assert_eq!(api.extension_id(), &ExtensionId::new("direct"));
        assert_eq!(api.generation(), Generation::new(1));
        assert!(api.capabilities().contains(TOOL_REGISTER));
        api.register_tool(tool("echo")).unwrap();
    }
    let snapshot = builder.finish();
    assert_eq!(snapshot.tools().len(), 1);
    assert_eq!(snapshot.extensions()[0].id, ExtensionId::new("direct"));
    // Direct extensions have no trait object; lifecycle callbacks are no-ops.
    futures::executor::block_on(snapshot.run_session_start(SessionStartReason::Initial)).unwrap();
}

struct NamedExtension {
    ops: Vec<(String, String)>,
}

#[async_trait]
impl Extension for NamedExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        for (name, marker) in &self.ops {
            api.register_tool(tool(name))?;
            api.register_command(RegisteredCommand::new(
                name.clone(),
                marker.clone(),
                Arc::new(EchoCommand {
                    prefix: marker.clone(),
                }),
            ))?;
            api.register_provider(provider(name))?;
            api.register_skill(RegisteredSkill::new(
                name.clone(),
                marker.clone(),
                marker.clone(),
            ))?;
            api.register_template(RegisteredTemplate::new(
                name.clone(),
                marker.clone(),
                marker.clone(),
            ))?;
            api.register_extension_value(
                SUBAGENT_REGISTER,
                ExtensionValue::new("demo", name, json!({ "name": name, "description": marker })),
            )?;
        }
        Ok(())
    }
}

#[test]
fn later_named_registrations_override_earlier_ones() {
    futures::executor::block_on(async {
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        builder
            .add_extension(
                "a",
                manifest("a"),
                NamedExtension {
                    ops: vec![
                        ("x".to_string(), "a1".to_string()),
                        ("y".to_string(), "a2".to_string()),
                    ],
                },
            )
            .await
            .unwrap();
        builder
            .add_extension(
                "b",
                manifest("b"),
                NamedExtension {
                    ops: vec![("x".to_string(), "b1".to_string())],
                },
            )
            .await
            .unwrap();
        let snapshot = builder.finish();

        // Winners keep the order of their winning registration: A's y then B's x.
        let tool_names: Vec<_> = snapshot
            .tools()
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        assert_eq!(tool_names, ["y", "x"]);
        let infos = snapshot.command_infos();
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].name, "y");
        assert_eq!(infos[0].description, "a2");
        assert_eq!(infos[1].name, "x");
        assert_eq!(infos[1].description, "b1");
        assert_eq!(
            snapshot.run_command("x", "arg").await.unwrap(),
            Some("b1:arg".to_string())
        );
        assert_eq!(
            snapshot.run_command("y", "arg").await.unwrap(),
            Some("a2:arg".to_string())
        );
        let provider_names: Vec<_> = snapshot
            .providers()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(provider_names, ["y", "x"]);
        let skill_names: Vec<_> = snapshot.skills().into_iter().map(|s| s.name).collect();
        assert_eq!(skill_names, ["y", "x"]);
        assert_eq!(snapshot.skills()[1].instructions, "b1");
        let template_names: Vec<_> = snapshot.templates().into_iter().map(|t| t.name).collect();
        assert_eq!(template_names, ["y", "x"]);
        assert_eq!(snapshot.templates()[1].template, "b1");
        let values = snapshot.extension_values_of_kind("demo");
        let value_names: Vec<_> = values.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(value_names, ["y", "x"]);
        assert_eq!(values[1].value["description"], "b1");
    });
}

#[test]
fn unregister_removes_registration_without_revealing_overridden_entries() {
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    let handle_a;
    let handle_b;
    {
        let mut api = builder
            .begin_extension("a", manifest_with_requires("a", &[TOOL_REGISTER]))
            .unwrap();
        handle_a = api.register_tool(tool("x")).unwrap();
    }
    {
        let mut api = builder
            .begin_extension("b", manifest_with_requires("b", &[TOOL_REGISTER]))
            .unwrap();
        handle_b = api.register_tool(tool("x")).unwrap();
    }
    builder.unregister(handle_b.clone()).unwrap();
    // A's earlier registration stays suppressed; no re-reveal.
    let snapshot = builder.finish();
    assert!(snapshot.tools().is_empty());

    let _ = handle_a;
}

#[test]
fn unregister_removes_active_registrations_and_reports_unknown_handles() {
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    let keep;
    let remove;
    {
        let mut api = builder
            .begin_extension(
                "ext",
                manifest_with_requires("ext", &[TOOL_REGISTER, HOOK_REGISTER, EVENT_SUBSCRIBE]),
            )
            .unwrap();
        keep = api.register_tool(tool("keep")).unwrap();
        remove = api.register_tool(tool("remove")).unwrap();
        api.register_hook(recording_hook("h", &Arc::new(Mutex::new(Vec::new()))))
            .unwrap();
        api.on(
            EventKind::AgentStart,
            recording_handler("h", &Arc::new(Mutex::new(Vec::new())), false),
        )
        .unwrap();
    }
    builder.unregister(remove).unwrap();
    let missing = RegistrationHandle {
        extension_id: ExtensionId::new("ext"),
        id: RegistrationId::new(999),
        generation: Generation::new(1),
    };
    let error = builder.unregister(missing).unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    let wrong_owner = RegistrationHandle {
        extension_id: ExtensionId::new("other"),
        id: keep.id,
        generation: keep.generation,
    };
    let error = builder.unregister(wrong_owner).unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);

    let snapshot = builder.finish();
    let names: Vec<_> = snapshot
        .tools()
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(names, ["keep"]);
    assert_eq!(snapshot.hooks().len(), 1);
    assert_eq!(snapshot.event_handlers(EventKind::AgentStart).len(), 1);
}

struct OrderedExtension {
    label: String,
    hook_log: Arc<Mutex<Vec<String>>>,
    handler_log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Extension for OrderedExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        api.register_hook(recording_hook(&self.label, &self.hook_log))?;
        api.register_hook(recording_hook(&self.label, &self.hook_log))?;
        api.register_middleware(recording_middleware(&self.label))?;
        api.on(
            EventKind::AgentStart,
            recording_handler(&self.label, &self.handler_log, false),
        )?;
        Ok(())
    }
}

#[test]
fn hooks_middleware_and_handlers_preserve_load_and_registration_order() {
    futures::executor::block_on(async {
        let hook_log = Arc::new(Mutex::new(Vec::new()));
        let handler_log = Arc::new(Mutex::new(Vec::new()));
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        for label in ["a", "b"] {
            builder
                .add_extension(
                    label,
                    manifest(label),
                    OrderedExtension {
                        label: label.to_string(),
                        hook_log: Arc::clone(&hook_log),
                        handler_log: Arc::clone(&handler_log),
                    },
                )
                .await
                .unwrap();
        }
        let snapshot = builder.finish();
        let hooks = snapshot.hook_registry();
        hooks.emit(&HookEvent::AgentStart).await.unwrap();
        assert_eq!(*hook_log.lock().unwrap(), ["a", "a", "b", "b"]);

        let middlewares = snapshot.middleware_registry();
        assert_eq!(run_system_prompt_chain(&middlewares).await, ["a", "b"]);

        snapshot
            .notify_event(&ExtensionEvent::AgentStart)
            .await
            .unwrap();
        assert_eq!(
            *handler_log.lock().unwrap(),
            ["a:agent_start:a:g1", "b:agent_start:b:g1"]
        );
        assert_eq!(snapshot.event_handlers(EventKind::AgentStart).len(), 2);
    });
}

#[test]
fn event_dispatch_contains_errors_for_notify_and_is_strict_for_dispatch() {
    futures::executor::block_on(async {
        let log = Arc::new(Mutex::new(Vec::new()));
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        {
            let mut api = builder
                .begin_extension("ext", manifest_with_requires("ext", &[EVENT_SUBSCRIBE]))
                .unwrap();
            api.on(EventKind::Custom, recording_handler("fail", &log, true))
                .unwrap();
            api.on(EventKind::Custom, recording_handler("after", &log, false))
                .unwrap();
            api.on(
                EventKind::ToolCallStart,
                recording_handler("other", &log, false),
            )
            .unwrap();
        }
        let snapshot = builder.finish();
        let event = ExtensionEvent::Custom {
            name: "ping".to_string(),
            payload: json!({ "n": 1 }),
        };

        let error = snapshot.dispatch_event(&event).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert_eq!(error.message, "handler boom");
        assert_eq!(log.lock().unwrap().len(), 1);

        log.lock().unwrap().clear();
        snapshot.notify_event(&event).await.unwrap();
        let entries = log.lock().unwrap().clone();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].starts_with("fail:custom:ext:g1"));
        assert!(entries[1].starts_with("after:custom:ext:g1"));

        // Handlers registered for another kind are not invoked.
        assert_eq!(snapshot.event_handlers(EventKind::ToolCallStart).len(), 1);
        snapshot
            .notify_event(&ExtensionEvent::AgentStart)
            .await
            .unwrap();
        assert_eq!(log.lock().unwrap().len(), 2);
    });
}

struct IntrospectionCommand;

#[async_trait]
impl CommandHandler for IntrospectionCommand {
    async fn execute(&self, args: &str, ctx: &CommandContext) -> Result<String, LoomError> {
        if args == "write" {
            return ctx.append_entry("cmd", json!({ "args": args }));
        }
        Ok(format!(
            "{}:{}:{}:{}",
            ctx.extension_id(),
            ctx.generation(),
            ctx.capabilities().contains(SESSION_WRITE),
            args
        ))
    }
}

struct CommandExtension;

#[async_trait]
impl Extension for CommandExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        api.register_command(RegisteredCommand::new(
            "introspect",
            "Inspect command context",
            Arc::new(IntrospectionCommand),
        ))?;
        Ok(())
    }
}

#[test]
fn commands_receive_registration_context_and_can_append_entries() {
    futures::executor::block_on(async {
        let sink = MemorySink::new();
        let host = ExtensionHost::default().with_entry_sink(sink.clone());
        let mut builder = host.begin_generation();
        builder
            .add_extension(
                "ext",
                manifest_with_requires("ext", &[COMMAND_REGISTER, SESSION_WRITE]),
                CommandExtension,
            )
            .await
            .unwrap();
        let snapshot = builder.publish().unwrap();

        let output = snapshot
            .run_command("introspect", "hello")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output, "ext:1:true:hello");

        let entry_id = snapshot
            .run_command("introspect", "write")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(entry_id, "entry-1");
        assert_eq!(
            sink.entries(),
            vec![("cmd".to_string(), json!({ "args": "write" }))]
        );
    });
}

#[test]
fn empty_registration_names_are_rejected() {
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension(
                "ext",
                manifest_with_requires(
                    "ext",
                    &[
                        TOOL_REGISTER,
                        COMMAND_REGISTER,
                        PROVIDER_REGISTER,
                        SKILL_REGISTER,
                        TEMPLATE_REGISTER,
                        SUBAGENT_REGISTER,
                    ],
                ),
            )
            .unwrap();
        let error = api.register_tool(tool("  ")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        let error = api
            .register_command(RegisteredCommand::new(
                "",
                "d",
                Arc::new(EchoCommand {
                    prefix: "p".to_string(),
                }),
            ))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        let error = api.register_provider(provider("")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        let error = api
            .register_skill(RegisteredSkill::new("", "d", "i"))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        let error = api
            .register_template(RegisteredTemplate::new("", "d", "t"))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        let error = api
            .register_extension_value(SUBAGENT_REGISTER, extension_value("  "))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        let error = api
            .register_extension_value(SUBAGENT_REGISTER, extension_value(""))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
    }
    let snapshot = builder.finish();
    assert!(snapshot.tools().is_empty());
    assert!(snapshot.commands().is_empty());
    assert!(snapshot.providers().is_empty());
    assert!(snapshot.skills().is_empty());
    assert!(snapshot.templates().is_empty());
    assert!(snapshot.extension_values().is_empty());
}

#[test]
fn register_extension_value_rejects_stale_generation_and_unregisters_active_handles() {
    let host = ExtensionHost::default();
    let mut builder1 = host.begin_generation();
    let mut stale_api = builder1
        .begin_extension(
            "stale",
            manifest_with_requires("stale", &[SUBAGENT_REGISTER]),
        )
        .unwrap();
    let builder2 = host.begin_generation();
    let error = stale_api
        .register_extension_value(SUBAGENT_REGISTER, extension_value("late"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("stale extension generation"),
        "{}",
        error.message
    );
    drop(stale_api);
    drop(builder2);
    let snapshot = builder1.finish();
    assert!(snapshot.extension_values().is_empty());

    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    let handle;
    {
        let mut api = builder
            .begin_extension("ext", manifest_with_requires("ext", &[SUBAGENT_REGISTER]))
            .unwrap();
        handle = api
            .register_extension_value(SUBAGENT_REGISTER, extension_value("worker"))
            .unwrap();
    }
    builder.unregister(handle).unwrap();
    assert!(builder.finish().extension_values().is_empty());
}

#[test]
fn extension_values_override_per_kind_and_name() {
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension("ext", manifest_with_requires("ext", &[SUBAGENT_REGISTER]))
            .unwrap();
        api.register_extension_value(
            SUBAGENT_REGISTER,
            ExtensionValue::new("alpha", "shared", json!(1)),
        )
        .unwrap();
        api.register_extension_value(
            SUBAGENT_REGISTER,
            ExtensionValue::new("beta", "shared", json!(2)),
        )
        .unwrap();
        api.register_extension_value(
            SUBAGENT_REGISTER,
            ExtensionValue::new("alpha", "shared", json!(3)),
        )
        .unwrap();
    }
    let snapshot = builder.finish();
    assert_eq!(
        snapshot.extension_values_of_kind("alpha"),
        vec![ExtensionValue::new("alpha", "shared", json!(3))]
    );
    assert_eq!(
        snapshot.extension_values_of_kind("beta"),
        vec![ExtensionValue::new("beta", "shared", json!(2))]
    );
}
