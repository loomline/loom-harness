use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{AgentEndReason, ContentBlock, ErrorKind, LoomError, Message, Role};
use loom_ext::*;
use serde_json::{Value, json};

mod support;
use support::*;

fn scope(session: &str, agent: &str) -> ExecutionScope {
    ExecutionScope {
        session_id: session.to_string(),
        agent_id: agent.to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: Some("model-x".to_string()),
        trigger: Some("user".to_string()),
        background_work: BackgroundWorkSummary {
            active: 1,
            queued: 2,
        },
        host: BTreeMap::from([("permission_mode".to_string(), json!("ask"))]),
    }
}

#[test]
fn event_kinds_include_new_kinds_with_roundtrip_parse() {
    let all = EventKind::ALL;
    assert_eq!(all.len(), 15);
    assert_eq!(EventKind::AgentSettled.as_str(), "agent_settled");
    assert_eq!(
        EventKind::ExtensionInputResult.as_str(),
        "extension_input_result"
    );
    assert_eq!(EventKind::ModelComplete.as_str(), "model_complete");
    for kind in all {
        assert_eq!(EventKind::parse(kind.as_str()), Some(kind));
        assert_eq!(kind.to_string(), kind.as_str());
        let json = serde_json::to_value(kind).unwrap();
        assert_eq!(json.as_str(), Some(kind.as_str()));
        let decoded: EventKind = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, kind);
    }
}

#[test]
fn session_start_new_fields_are_additive_and_optional() {
    let legacy: ExtensionEvent =
        serde_json::from_value(json!({ "type": "session_start", "reason": "initial" })).unwrap();
    assert_eq!(
        legacy,
        ExtensionEvent::SessionStart {
            reason: SessionStartReason::Initial,
            session_id: None,
            scope: None,
        }
    );
    let serialized = serde_json::to_value(&legacy).unwrap();
    assert_eq!(
        serialized.get("type").and_then(Value::as_str),
        Some("session_start")
    );
    assert!(serialized.get("session_id").is_none());
    assert!(serialized.get("scope").is_none());

    let event = ExtensionEvent::SessionStart {
        reason: SessionStartReason::Reload,
        session_id: Some("session-1".to_string()),
        scope: Some(scope("session-1", "agent-1")),
    };
    let value = serde_json::to_value(&event).unwrap();
    assert_eq!(value["session_id"], "session-1");
    assert_eq!(value["scope"]["session_id"], "session-1");
    let decoded: ExtensionEvent = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, event);
}

#[test]
fn agent_settled_input_result_and_model_complete_wire_shapes() {
    let event = ExtensionEvent::AgentSettled {
        scope: scope("session-1", "main"),
        branch: None,
        reason: None,
        error: None,
    };
    let value = serde_json::to_value(&event).unwrap();
    assert_eq!(value["type"], "agent_settled");
    assert_eq!(value["scope"]["agent_id"], "main");
    assert!(value.get("branch").is_none());
    assert!(value.get("reason").is_none());
    assert!(value.get("error").is_none());
    assert_eq!(
        serde_json::from_value::<ExtensionEvent>(value).unwrap(),
        event
    );

    let error = LoomError::new(ErrorKind::Upstream, "provider failed")
        .with_details(json!({ "http_status": 429 }));
    let full = ExtensionEvent::AgentSettled {
        scope: scope("session-1", "main"),
        branch: Some("branch-1".to_string()),
        reason: Some(AgentEndReason::Error),
        error: Some(error.clone()),
    };
    let value = serde_json::to_value(&full).unwrap();
    assert_eq!(value["branch"], "branch-1");
    assert_eq!(value["reason"], "error");
    assert_eq!(value["error"]["kind"], "upstream");
    assert_eq!(value["error"]["details"]["http_status"], 429);
    assert_eq!(
        serde_json::from_value::<ExtensionEvent>(value).unwrap(),
        full
    );

    let partial = ExtensionEvent::ExtensionInputResult {
        request_id: "req-1".to_string(),
        outcome: InputOutcome::Queued,
        reason: None,
    };
    let value = serde_json::to_value(&partial).unwrap();
    assert_eq!(value["type"], "extension_input_result");
    assert_eq!(value["outcome"], "queued");
    assert!(value.get("reason").is_none());
    assert_eq!(
        serde_json::from_value::<ExtensionEvent>(value).unwrap(),
        partial
    );

    let refused = ExtensionEvent::ExtensionInputResult {
        request_id: "req-2".to_string(),
        outcome: InputOutcome::Refused,
        reason: Some(InputRefusal::PendingUserInput),
    };
    let value = serde_json::to_value(&refused).unwrap();
    assert_eq!(value["reason"], "pending_user_input");
    assert_eq!(
        serde_json::from_value::<ExtensionEvent>(value).unwrap(),
        refused
    );

    let completed = ExtensionEvent::ModelComplete {
        job_id: "job-1".to_string(),
        purpose: "goal.verifier".to_string(),
        status: ModelJobStatus::Completed,
        result: None,
        error: None,
    };
    let value = serde_json::to_value(&completed).unwrap();
    assert_eq!(value["type"], "model_complete");
    assert_eq!(value["status"], "completed");
    assert!(value.get("result").is_none());
    assert!(value.get("error").is_none());
    assert_eq!(
        serde_json::from_value::<ExtensionEvent>(value).unwrap(),
        completed
    );

    let message = Message::new(Role::Assistant, vec![ContentBlock::text("passed")]);
    let with_result = ExtensionEvent::ModelComplete {
        job_id: "job-1".to_string(),
        purpose: "goal.verifier".to_string(),
        status: ModelJobStatus::Completed,
        result: Some(message),
        error: None,
    };
    let value = serde_json::to_value(&with_result).unwrap();
    assert_eq!(value["result"]["role"], "assistant");
    assert_eq!(
        serde_json::from_value::<ExtensionEvent>(value).unwrap(),
        with_result
    );

    let failed = ExtensionEvent::ModelComplete {
        job_id: "job-2".to_string(),
        purpose: "goal.verifier".to_string(),
        status: ModelJobStatus::Failed,
        result: None,
        error: Some(error),
    };
    let value = serde_json::to_value(&failed).unwrap();
    assert_eq!(value["error"]["kind"], "upstream");
    assert_eq!(
        serde_json::from_value::<ExtensionEvent>(value).unwrap(),
        failed
    );

    assert_eq!(
        ExtensionEvent::AgentSettled {
            scope: scope("s", "a"),
            branch: None,
            reason: None,
            error: None,
        }
        .kind(),
        EventKind::AgentSettled
    );
    assert_eq!(partial.kind(), EventKind::ExtensionInputResult);
    assert_eq!(completed.kind(), EventKind::ModelComplete);
}

struct ScopedLoggingHandler {
    label: &'static str,
    log: Arc<Mutex<Vec<String>>>,
    fail: bool,
    override_scoped: bool,
}

#[async_trait]
impl EventHandler for ScopedLoggingHandler {
    async fn handle(
        &self,
        event: &ExtensionEvent,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push(format!(
            "handle:{}:{}:{}",
            self.label,
            event.kind(),
            ctx.extension_id()
        ));
        if self.fail {
            Err(LoomError::new(ErrorKind::Internal, "handler boom"))
        } else {
            Ok(())
        }
    }

    async fn handle_scoped(
        &self,
        event: &ExtensionEvent,
        scope: &ExecutionScope,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        if self.override_scoped {
            self.log.lock().unwrap().push(format!(
                "scoped:{}:{}:{}:{}:{}",
                self.label,
                event.kind(),
                ctx.extension_id(),
                scope.session_id,
                scope.agent_kind as u8
            ));
            if self.fail {
                return Err(LoomError::new(ErrorKind::Internal, "scoped boom"));
            }
            Ok(())
        } else {
            self.handle(event, ctx).await
        }
    }
}

struct RegisterHandlerExtension {
    label: &'static str,
    log: Arc<Mutex<Vec<String>>>,
    fail: bool,
    override_scoped: bool,
}

#[async_trait]
impl Extension for RegisterHandlerExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        api.on(
            EventKind::AgentSettled,
            Arc::new(ScopedLoggingHandler {
                label: self.label,
                log: Arc::clone(&self.log),
                fail: self.fail,
                override_scoped: self.override_scoped,
            }),
        )?;
        Ok(())
    }
}

#[test]
fn scoped_dispatch_uses_handle_scoped_with_strict_and_notify_semantics() {
    futures::executor::block_on(async {
        let log = Arc::new(Mutex::new(Vec::new()));
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        builder
            .add_extension(
                "a",
                manifest_with_requires("a", &[EVENT_SUBSCRIBE]),
                RegisterHandlerExtension {
                    label: "a",
                    log: Arc::clone(&log),
                    fail: true,
                    override_scoped: true,
                },
            )
            .await
            .unwrap();
        builder
            .add_extension(
                "b",
                manifest_with_requires("b", &[EVENT_SUBSCRIBE]),
                RegisterHandlerExtension {
                    label: "b",
                    log: Arc::clone(&log),
                    fail: false,
                    override_scoped: true,
                },
            )
            .await
            .unwrap();
        let snapshot = builder.finish();
        let event = ExtensionEvent::AgentSettled {
            scope: scope("s1", "a1"),
            branch: None,
            reason: None,
            error: None,
        };
        let scoped = scope("s1", "a1");

        let error = snapshot
            .dispatch_event_with_scope(&event, &scoped)
            .await
            .unwrap_err();
        assert!(error.message.contains("scoped boom"));
        assert_eq!(log.lock().unwrap().len(), 1);

        log.lock().unwrap().clear();
        snapshot
            .notify_event_with_scope(&event, &scoped)
            .await
            .unwrap();
        let entries = log.lock().unwrap().clone();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].starts_with("scoped:a:agent_settled:a:s1:"));
        assert!(entries[1].starts_with("scoped:b:agent_settled:b:s1:"));

        // Default handle_scoped falls back to handle.
        log.lock().unwrap().clear();
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        builder
            .add_extension(
                "c",
                manifest_with_requires("c", &[EVENT_SUBSCRIBE]),
                RegisterHandlerExtension {
                    label: "c",
                    log: Arc::clone(&log),
                    fail: false,
                    override_scoped: false,
                },
            )
            .await
            .unwrap();
        let snapshot = builder.finish();
        notify_event_with_scope(&snapshot, &event, &scoped)
            .await
            .unwrap();
        assert_eq!(log.lock().unwrap().as_slice(), ["handle:c:agent_settled:c"]);
        assert!(log.lock().unwrap()[0].starts_with("handle:"));
    });
}

struct TestSettledHandler {
    label: &'static str,
    log: Arc<Mutex<Vec<String>>>,
    request: Option<RuntimeInputRequest>,
    fail: bool,
}

#[async_trait]
impl SettledHandler for TestSettledHandler {
    async fn on_settled(
        &self,
        event: &ExtensionEvent,
        ctx: &ExtensionContext,
    ) -> Result<Option<RuntimeInputRequest>, LoomError> {
        self.log.lock().unwrap().push(format!(
            "settled:{}:{}:{}",
            self.label,
            event.kind(),
            ctx.extension_id()
        ));
        if self.fail {
            return Err(LoomError::new(ErrorKind::Internal, "settled boom"));
        }
        Ok(self.request.clone())
    }
}

fn settled_request(label: &str) -> RuntimeInputRequest {
    RuntimeInputRequest::new(
        label,
        InputDelivery::StartIfIdle,
        format!("idem-{label}"),
        loom_core::AgentInput::text(format!("continue {label}")),
    )
}

#[test]
fn settled_handler_registration_requires_capability_and_current_generation() {
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension("no-cap", manifest_with_requires("no-cap", &[]))
            .unwrap();
        let error = api
            .on_settled(Arc::new(TestSettledHandler {
                label: "x",
                log: Arc::new(Mutex::new(Vec::new())),
                request: None,
                fail: false,
            }))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
        assert!(error.message.contains(EVENT_SUBSCRIBE));
    }
    let mut api = builder
        .begin_extension("ext", manifest_with_requires("ext", &[EVENT_SUBSCRIBE]))
        .unwrap();
    let _handle = api
        .on_settled(Arc::new(TestSettledHandler {
            label: "x",
            log: Arc::new(Mutex::new(Vec::new())),
            request: None,
            fail: false,
        }))
        .unwrap();

    // A stale API cannot register a settled handler.
    let builder2 = host.begin_generation();
    let error = api
        .on_settled(Arc::new(TestSettledHandler {
            label: "late",
            log: Arc::new(Mutex::new(Vec::new())),
            request: None,
            fail: false,
        }))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("stale extension generation"));
    drop(api);
    drop(builder2);
    drop(builder);

    // Old handle cannot unregister under a newer generation.
    let host = ExtensionHost::default();
    let handle;
    {
        let mut builder = host.begin_generation();
        let mut api = builder
            .begin_extension("ext", manifest_with_requires("ext", &[EVENT_SUBSCRIBE]))
            .unwrap();
        handle = api
            .on_settled(Arc::new(TestSettledHandler {
                label: "x",
                log: Arc::new(Mutex::new(Vec::new())),
                request: None,
                fail: false,
            }))
            .unwrap();
        drop(api);
        let snapshot = builder.publish().unwrap();
        assert_eq!(snapshot.settled_handlers().len(), 1);
    }
    let mut builder3 = host.begin_generation();
    let error = builder3.unregister(handle).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("stale extension generation"));
}

#[test]
fn settled_handlers_collect_in_order_and_skip_none_and_errors() {
    futures::executor::block_on(async {
        let log = Arc::new(Mutex::new(Vec::new()));
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        {
            let mut api = builder
                .begin_extension(
                    "a",
                    manifest_with_requires("a", &[EVENT_SUBSCRIBE, TURN_REQUEST]),
                )
                .unwrap();
            api.on_settled(Arc::new(TestSettledHandler {
                label: "a1",
                log: Arc::clone(&log),
                request: Some(settled_request("a1")),
                fail: false,
            }))
            .unwrap();
            api.on_settled(Arc::new(TestSettledHandler {
                label: "a2",
                log: Arc::clone(&log),
                request: None,
                fail: true,
            }))
            .unwrap();
            api.on_settled(Arc::new(TestSettledHandler {
                label: "a3",
                log: Arc::clone(&log),
                request: None,
                fail: false,
            }))
            .unwrap();
        }
        {
            let mut api = builder
                .begin_extension("b", manifest_with_requires("b", &[EVENT_SUBSCRIBE]))
                .unwrap();
            api.on_settled(Arc::new(TestSettledHandler {
                label: "b1",
                log: Arc::clone(&log),
                request: Some(settled_request("b1")),
                fail: false,
            }))
            .unwrap();
        }
        let snapshot = builder.finish();
        assert_eq!(snapshot.settled_handlers().len(), 4);
        let settled = snapshot.settled_handlers();
        assert_eq!(settled[0].1.extension_id().as_str(), "a");
        assert_eq!(settled[3].1.extension_id().as_str(), "b");

        let event = ExtensionEvent::AgentSettled {
            scope: scope("s1", "a1"),
            branch: None,
            reason: None,
            error: None,
        };
        let requests = collect_settled_requests(&snapshot, &event).await;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].request.trigger, "a1");
        assert_eq!(requests[0].request.source, "");
        assert_eq!(requests[0].context.extension_id().as_str(), "a");
        assert!(requests[0].context.capabilities().contains(TURN_REQUEST));
        assert_eq!(requests[1].request.trigger, "b1");
        assert_eq!(requests[1].context.extension_id().as_str(), "b");
        // Missing turn:request is preserved for host admission to refuse.
        assert!(!requests[1].context.capabilities().contains(TURN_REQUEST));

        let log = log.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![
                "settled:a1:agent_settled:a",
                "settled:a2:agent_settled:a",
                "settled:a3:agent_settled:a",
                "settled:b1:agent_settled:b",
            ]
        );
    });
}

#[test]
fn settled_handler_unregister_removes_entry() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension("a", manifest_with_requires("a", &[EVENT_SUBSCRIBE]))
            .unwrap();
        let first = api
            .on_settled(Arc::new(TestSettledHandler {
                label: "first",
                log: Arc::clone(&log),
                request: Some(settled_request("first")),
                fail: false,
            }))
            .unwrap();
        api.on_settled(Arc::new(TestSettledHandler {
            label: "second",
            log: Arc::clone(&log),
            request: Some(settled_request("second")),
            fail: false,
        }))
        .unwrap();
        api.unregister(first).unwrap();
    }
    let snapshot = builder.finish();
    let handlers = snapshot.settled_handlers();
    assert_eq!(handlers.len(), 1);
    let event = ExtensionEvent::AgentSettled {
        scope: scope("s", "a"),
        branch: None,
        reason: None,
        error: None,
    };
    let requests = futures::executor::block_on(collect_settled_requests(&snapshot, &event));
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].request.trigger, "second");
}

struct ConfigObserver {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl EventHandler for ConfigObserver {
    async fn handle(
        &self,
        _event: &ExtensionEvent,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        let config = ctx
            .config()
            .and_then(|value| serde_json::to_string(value).ok())
            .unwrap_or_else(|| "none".to_string());
        let scope = ctx
            .scope()
            .map(|scope| format!("{}:{}", scope.session_id, scope.agent_id))
            .unwrap_or_else(|| "none".to_string());
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:{}:{}", ctx.extension_id(), config, scope));
        Ok(())
    }
}

struct RegisterObserver {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Extension for RegisterObserver {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        api.on(
            EventKind::TurnStart,
            Arc::new(ConfigObserver {
                log: Arc::clone(&self.log),
            }),
        )?;
        Ok(())
    }
}

#[test]
fn builder_injects_config_by_manifest_name_then_id_and_scope() {
    futures::executor::block_on(async {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut configs = BTreeMap::new();
        configs.insert("by-name".to_string(), json!({ "budget": 10 }));
        configs.insert("by-id".to_string(), json!({ "budget": 20 }));
        let host = ExtensionHost::default().with_extension_configs(configs);
        let mut builder = host.begin_generation();
        builder.set_scope(Some(scope("session-9", "main")));
        builder
            .add_extension(
                "first-id",
                manifest_with_requires("by-name", &[EVENT_SUBSCRIBE]),
                RegisterObserver {
                    log: Arc::clone(&log),
                },
            )
            .await
            .unwrap();
        builder
            .add_extension(
                "by-id",
                manifest_with_requires("other-name", &[EVENT_SUBSCRIBE]),
                RegisterObserver {
                    log: Arc::clone(&log),
                },
            )
            .await
            .unwrap();
        builder
            .add_extension(
                "unconfigured",
                manifest_with_requires("missing", &[EVENT_SUBSCRIBE]),
                RegisterObserver {
                    log: Arc::clone(&log),
                },
            )
            .await
            .unwrap();
        let snapshot = builder.finish();
        snapshot
            .notify_event(&ExtensionEvent::TurnStart { turn: 1 })
            .await
            .unwrap();
        let entries = log.lock().unwrap().clone();
        assert_eq!(
            entries,
            vec![
                "first-id:{\"budget\":10}:session-9:main",
                "by-id:{\"budget\":20}:session-9:main",
                "unconfigured:none:session-9:main",
            ]
        );
    });
}
