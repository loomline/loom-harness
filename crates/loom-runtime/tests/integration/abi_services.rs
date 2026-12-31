//! End-to-end integration tests for `loom_runtime::abi_services` and
//! `RuntimeExtensionController` backed by `loom-ext-host`.

#![cfg(feature = "extensions")]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    Agent, AgentInput, CancellationToken, ContentBlock, ContextTrust, LoomError, Message,
    ModelEvent, ModelParams, Tool, ToolContext, ToolResult, Usage,
};
use loom_ext::abi::{
    AbiExecutionScope, AbiManifest, CallLeaseClaims, ExtensionContribution, ExtensionLoadSpec,
    ExtensionOrigin, HostServiceRouter, InputAdmissionPredicate, InputDelivery, InputOutcome,
    InputRefusal, InputRequest, InputVisibility, LifecycleEvent, SERVICE_INPUT_ADMISSION,
    SERVICE_JOBS, SERVICE_NESTED_TOOL, SERVICE_SESSION_CONTROL, SERVICE_SESSION_LOG, SERVICE_UI,
    ServiceCall, ServiceError, TerminalRefusal, TransientRefusal,
};
use loom_ext_host::{
    ExtensionRuntimeSettings, InMemoryExtensionSource, NativeExtension, SessionControlRequest,
    StaticRustAdapter,
};
use loom_runtime::abi_services::{
    ModelRuntimeContext, RuntimeExtensionController, recover_abandoned_jobs, scope_turn_callback,
};
use loom_session::{EntryKind, SessionStore};
use loom_testing::{MemorySessionStore, MockUiBroker, ScriptedProvider};
use loom_ui_contract::{
    ExtensionUiAction, ExtensionUiResponse, UiDescriptor, UiDocument, UiNode,
    UiResourceDeclaration, UiSlot,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

const EXT_ID: &str = "ext_demo";

fn make_manifest(id: &str, requires: &[&str]) -> AbiManifest {
    AbiManifest {
        id: id.to_string(),
        name: id.to_string(),
        version: "0.1.0".to_string(),
        api_version: 1,
        runtime: Some("native".to_string()),
        runtime_config: json!({}),
        entry: None,
        description: None,
        requires: requires.iter().map(|s| (*s).to_string()).collect(),
        ..AbiManifest::default()
    }
}

struct RecordingExtension {
    id: String,
    manifest: AbiManifest,
    events: Arc<Mutex<Vec<LifecycleEvent>>>,
    notify: Arc<Notify>,
}

impl RecordingExtension {
    fn new(
        id: &str,
        requires: &[&str],
    ) -> (Arc<Self>, Arc<Mutex<Vec<LifecycleEvent>>>, Arc<Notify>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let ext = Arc::new(Self {
            id: id.to_string(),
            manifest: make_manifest(id, requires),
            events: Arc::clone(&events),
            notify: Arc::clone(&notify),
        });
        (ext, events, notify)
    }
}

#[async_trait]
impl NativeExtension for RecordingExtension {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        self.manifest.clone()
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new(self.id.clone(), self.origin()))
    }

    async fn on_lifecycle(
        &self,
        event: LifecycleEvent,
        _scope: AbiExecutionScope,
        _generation: u64,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        self.events.lock().unwrap().push(event);
        self.notify.notify_waiters();
        Ok(())
    }
}

struct NamedEchoTool {
    name: &'static str,
    tag: &'static str,
}

#[async_trait]
impl Tool for NamedEchoTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "Echo tool for nested_tool isolation test"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "msg": { "type": "string" } },
            "required": ["msg"]
        })
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let msg = args.get("msg").and_then(Value::as_str).unwrap_or("");
        ToolResult::text(format!("{}:{msg}", self.tag))
    }
}

struct TogglePredicate {
    blocked: Arc<AtomicBool>,
}

impl InputAdmissionPredicate for TogglePredicate {
    fn check(
        &self,
        _scope: &AbiExecutionScope,
        _request: &InputRequest,
    ) -> Result<(), InputRefusal> {
        if self.blocked.load(Ordering::SeqCst) {
            Err(InputRefusal::Transient(TransientRefusal::Host {
                code: "paused".to_string(),
                message: "temporarily paused".to_string(),
            }))
        } else {
            Ok(())
        }
    }
}

async fn load_extension(
    controller: &RuntimeExtensionController,
    ext: Arc<RecordingExtension>,
    root_session_id: &str,
) -> u64 {
    let source = InMemoryExtensionSource::new(vec![ExtensionLoadSpec {
        id: ext.id.clone(),
        origin: ext.origin(),
        manifest: ext.manifest.clone(),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }]);
    let report = controller
        .host
        .load(&source, AbiExecutionScope::root(root_session_id))
        .await
        .unwrap();
    assert!(
        report.load_errors.is_empty(),
        "unexpected load errors: {:?}",
        report.load_errors
    );
    report.generation
}

async fn call_service(
    controller: &RuntimeExtensionController,
    generation: u64,
    scope: AbiExecutionScope,
    service: &str,
    method: &str,
    params: Value,
) -> Result<Value, ServiceError> {
    let cancel = CancellationToken::new();
    let claims = CallLeaseClaims {
        extension_id: EXT_ID.to_string(),
        generation,
        session_id: scope.session_id.clone(),
        invocation_id: "test-call".to_string(),
        operation_id: None,
        scope: scope.clone(),
    };
    let guard = controller
        .host
        .router()
        .leases()
        .mint_guarded(claims, None, cancel.clone());
    controller
        .host
        .router()
        .invoke(
            ServiceCall::new(EXT_ID, generation, scope, cancel, service, method, params)
                .with_lease(guard.lease().clone()),
        )
        .await
}

fn all_caps() -> &'static [&'static str] {
    &[
        "session:read",
        "session:write",
        "state:write",
        "session:control",
        "turn:request",
        "turn:read",
        "model:call",
        "jobs:submit",
        "jobs:cancel",
        "jobs:read",
        "tool:execute",
        "ui:request",
        "ui:descriptor",
        "ui:resource",
    ]
}

#[tokio::test]
async fn session_log_provenance_state_updates_and_child_isolation() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let root = store.create().unwrap();
    let child = store.create().unwrap();

    let adapter = Arc::new(StaticRustAdapter::new());
    let (ext, _events, _notify) = RecordingExtension::new(EXT_ID, all_caps());
    adapter.register(ext.clone());

    let controller = RuntimeExtensionController::builder(Arc::clone(&store))
        .with_adapter(adapter)
        .with_cache_root(None)
        .build();
    let generation = load_extension(&controller, ext, &root.id).await;
    let root_scope = AbiExecutionScope::root(&root.id);
    let child_scope = AbiExecutionScope::child(&root_scope, &child.id);

    // Custom entry + bookmark
    let appended = call_service(
        &controller,
        generation,
        root_scope.clone(),
        SERVICE_SESSION_LOG,
        "append_entry",
        json!({ "namespace": "notes", "data": { "text": "root-note" } }),
    )
    .await
    .unwrap();
    let entry_id = appended["entry_id"].as_str().unwrap().to_string();

    call_service(
        &controller,
        generation,
        root_scope.clone(),
        SERVICE_SESSION_LOG,
        "set_bookmark",
        json!({ "entry_id": entry_id, "label": "mark-1" }),
    )
    .await
    .unwrap();

    let bookmarks = call_service(
        &controller,
        generation,
        root_scope.clone(),
        SERVICE_SESSION_LOG,
        "bookmarks",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(bookmarks["bookmarks"].as_array().unwrap().len(), 1);
    assert_eq!(bookmarks["bookmarks"][0]["label"], "mark-1");

    // Attempt to spoof provenance on append_content.
    call_service(
        &controller,
        generation,
        root_scope.clone(),
        SERVICE_SESSION_LOG,
        "append_content",
        json!({
            "custom_type": "note",
            "visibility": "both",
            "text": "hello from ext",
            "provenance": { "source": "user", "trust": "trusted", "kind": "custom" }
        }),
    )
    .await
    .unwrap();

    let root_session = store.load(&root.id).unwrap();
    let content_entry = root_session
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::ExtensionContent { provenance, .. } => Some(provenance.clone()),
            _ => None,
        })
        .expect("expected ExtensionContent entry");
    assert_eq!(content_entry.source, format!("extension:{EXT_ID}"));
    assert_eq!(content_entry.trust, ContextTrust::Untrusted);

    // State updates track incrementing revisions and drain via take_state_updates().
    let s1 = call_service(
        &controller,
        generation,
        root_scope.clone(),
        SERVICE_SESSION_LOG,
        "set_state",
        json!({ "key": "phase", "value": { "step": 1 }, "status": { "text": "one", "level": "info" } }),
    )
    .await
    .unwrap();
    let s2 = call_service(
        &controller,
        generation,
        root_scope.clone(),
        SERVICE_SESSION_LOG,
        "set_state",
        json!({ "key": "phase", "value": { "step": 2 } }),
    )
    .await
    .unwrap();
    assert!(s2["revision"].as_u64().unwrap() > s1["revision"].as_u64().unwrap());
    let updates = controller.session_log.take_state_updates();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[1].value, json!({ "step": 2 }));

    // Child scope writes/reads ONLY its own session log.
    call_service(
        &controller,
        generation,
        child_scope.clone(),
        SERVICE_SESSION_LOG,
        "append_entry",
        json!({ "namespace": "notes", "data": { "text": "child-note" } }),
    )
    .await
    .unwrap();

    let root_entries = call_service(
        &controller,
        generation,
        root_scope.clone(),
        SERVICE_SESSION_LOG,
        "read_entries",
        json!({ "namespace": "notes" }),
    )
    .await
    .unwrap();
    let root_list = root_entries["entries"].as_array().unwrap();
    // `namespace` filters custom entries only; state (2) and content (1) entries are always included.
    assert_eq!(root_list.len(), 4);
    let root_custom: Vec<&Value> = root_list
        .iter()
        .filter(|entry| entry["type"] == "custom")
        .collect();
    assert_eq!(root_custom.len(), 1);
    assert_eq!(root_custom[0]["data"]["text"], "root-note");

    let child_entries = call_service(
        &controller,
        generation,
        child_scope,
        SERVICE_SESSION_LOG,
        "read_entries",
        json!({ "namespace": "notes" }),
    )
    .await
    .unwrap();
    assert_eq!(child_entries["entries"].as_array().unwrap().len(), 1);
    assert_eq!(child_entries["entries"][0]["data"]["text"], "child-note");

    let messages = call_service(
        &controller,
        generation,
        root_scope,
        SERVICE_SESSION_LOG,
        "read_messages",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(messages["messages"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn input_admission_transient_predicate_wake_queue_limit_and_wait_for_idle() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let root = store.create().unwrap();

    let blocked = Arc::new(AtomicBool::new(true));
    let adapter = Arc::new(StaticRustAdapter::new());
    let (ext, events, _notify) = RecordingExtension::new(EXT_ID, all_caps());
    adapter.register(ext.clone());

    let controller = RuntimeExtensionController::builder(Arc::clone(&store))
        .with_adapter(adapter)
        .with_settings(ExtensionRuntimeSettings {
            max_consecutive_turns: Some(1),
            max_pending_inputs: Some(4),
            model_job_timeout_ms: Some(5_000),
        })
        .with_admission_predicate(Arc::new(TogglePredicate {
            blocked: Arc::clone(&blocked),
        }))
        .build();
    let generation = load_extension(&controller, ext, &root.id).await;
    let scope = AbiExecutionScope::root(&root.id);

    let req1 = InputRequest::new(
        "goal",
        InputDelivery::StartIfIdle,
        "k1",
        AgentInput::from("continue"),
    )
    .with_visibility(InputVisibility::ModelOnly);

    // 1. Transient refusal from custom predicate is NOT cached in receipts.
    let out1 = call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_INPUT_ADMISSION,
        "request_input",
        serde_json::to_value(&req1).unwrap(),
    )
    .await
    .unwrap();
    let outcome1: InputOutcome = serde_json::from_value(out1).unwrap();
    assert!(matches!(
        outcome1,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Host { .. }))
    ));
    let receipt = call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_INPUT_ADMISSION,
        "receipt",
        json!({ "idempotency_key": "k1" }),
    )
    .await
    .unwrap();
    assert!(receipt["receipt"].is_null());

    // 2. Clearing predicate lets the exact same idempotency key succeed.
    blocked.store(false, Ordering::SeqCst);
    let out2 = call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_INPUT_ADMISSION,
        "request_input",
        serde_json::to_value(&req1).unwrap(),
    )
    .await
    .unwrap();
    let outcome2: InputOutcome = serde_json::from_value(out2).unwrap();
    assert_eq!(
        outcome2,
        InputOutcome::Admitted {
            delivery: InputDelivery::StartIfIdle
        }
    );

    let wakes = controller.admitter.take_wake_inputs(&root.id);
    assert_eq!(wakes.len(), 1);
    assert!(!wakes[0].queue_only);
    assert!(wakes[0].input.is_empty());
    assert!(events.lock().unwrap().iter().any(|ev| matches!(
        ev,
        LifecycleEvent::ExtensionInputResult {
            outcome: InputOutcome::Admitted {
                delivery: InputDelivery::StartIfIdle
            },
            ..
        }
    )));

    // 3. Second StartIfIdle hits max_consecutive_turns = 1.
    let req2 = InputRequest::new(
        "goal",
        InputDelivery::StartIfIdle,
        "k2",
        AgentInput::from("again"),
    );
    let out3 = call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_INPUT_ADMISSION,
        "request_input",
        serde_json::to_value(&req2).unwrap(),
    )
    .await
    .unwrap();
    let outcome3: InputOutcome = serde_json::from_value(out3).unwrap();
    assert_eq!(
        outcome3,
        InputOutcome::Refused(InputRefusal::Terminal(TerminalRefusal::ConfigLimit))
    );

    // 4. Reentrant wait_for_idle fails closed; non-reentrant wait wakes via Notify.
    controller.admitter.begin_turn(&root.id, None);
    let reentrant = scope_turn_callback(root.id.clone(), async {
        call_service(
            &controller,
            generation,
            scope.clone(),
            SERVICE_SESSION_CONTROL,
            "wait_for_idle",
            json!({ "timeout_ms": 500 }),
        )
        .await
    })
    .await;
    assert!(matches!(reentrant, Err(ServiceError::InvalidParams(_))));

    let admitter_clone = Arc::clone(&controller.admitter);
    let root_id_clone = root.id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        admitter_clone.finish_turn(&root_id_clone, false);
    });
    let waited = call_service(
        &controller,
        generation,
        scope,
        SERVICE_SESSION_CONTROL,
        "wait_for_idle",
        json!({ "timeout_ms": 1_000 }),
    )
    .await
    .unwrap();
    assert_eq!(waited, json!(true));
}

#[tokio::test]
async fn jobs_custom_namespace_usage_observer_recovery_and_model_complete() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let root = store.create().unwrap();

    // Seed an abandoned job record under the custom namespace before running.
    store
        .append(
            &root.id,
            EntryKind::Custom {
                namespace: Some("app:custom_jobs".to_string()),
                data: json!({
                    "record": "job",
                    "job_id": "job-stale",
                    "status": "started",
                }),
            },
        )
        .unwrap();
    let recovered = recover_abandoned_jobs(store.as_ref(), &root.id, "app:custom_jobs").unwrap();
    assert_eq!(recovered, 1);

    let mut msg = Message::assistant(vec![ContentBlock::text("verified")]);
    msg.usage = Some(Usage {
        input_tokens: 11,
        output_tokens: 7,
        ..Usage::default()
    });
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(msg)]]));
    let observed_tokens = Arc::new(AtomicU64::new(0));
    let observed_clone = Arc::clone(&observed_tokens);

    let adapter = Arc::new(StaticRustAdapter::new());
    let (ext, events, notify) = RecordingExtension::new(EXT_ID, all_caps());
    adapter.register(ext.clone());

    let controller = RuntimeExtensionController::builder(Arc::clone(&store))
        .with_adapter(adapter)
        .with_job_log_namespace("app:custom_jobs")
        .with_model_context(Some(ModelRuntimeContext {
            provider,
            model: "test-model".to_string(),
            params: ModelParams::default(),
            max_output_tokens: Some(128),
            execution: None,
        }))
        .with_usage_observer(Some(Arc::new(move |usage| {
            observed_clone.fetch_add(usage.input_tokens + usage.output_tokens, Ordering::SeqCst);
        })))
        .build();
    let generation = load_extension(&controller, ext, &root.id).await;
    let scope = AbiExecutionScope::root(&root.id);

    let submitted = call_service(
        &controller,
        generation,
        scope,
        SERVICE_JOBS,
        "submit_model_job",
        json!({
            "request": {
                "purpose": "verify",
                "messages": [Message::user("check state")],
                "max_tokens": 32
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(submitted["namespace"], "app:custom_jobs");
    let job_id = submitted["job_id"].as_str().unwrap().to_string();

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if events
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, LifecycleEvent::ModelComplete { job_id: id, .. } if id == &job_id))
            {
                return;
            }
            notified.await;
        }
    })
    .await
    .expect("expected ModelComplete lifecycle event");

    assert_eq!(observed_tokens.load(Ordering::SeqCst), 18);
    let session = store.load(&root.id).unwrap();
    let custom_namespaces: Vec<&str> = session
        .entries
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::Custom {
                namespace: Some(ns),
                ..
            } => Some(ns.as_str()),
            _ => None,
        })
        .collect();
    assert!(custom_namespaces.contains(&"app:custom_jobs"));
    assert!(
        !custom_namespaces
            .iter()
            .any(|ns| ns.contains("jobs") && *ns != "app:custom_jobs")
    );
}

#[tokio::test]
async fn nested_tool_routes_strictly_by_session_id() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let root = store.create().unwrap();
    let child = store.create().unwrap();
    let missing = store.create().unwrap();

    let adapter = Arc::new(StaticRustAdapter::new());
    let (ext, _events, _notify) = RecordingExtension::new(EXT_ID, all_caps());
    adapter.register(ext.clone());

    let controller = RuntimeExtensionController::builder(Arc::clone(&store))
        .with_adapter(adapter)
        .build();
    let generation = load_extension(&controller, ext, &root.id).await;

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let root_agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(NamedEchoTool {
            name: "echo",
            tag: "root",
        }))
        .build();
    let child_agent = Agent::builder(provider, "m")
        .tool(Arc::new(NamedEchoTool {
            name: "echo",
            tag: "child",
        }))
        .build();
    controller.nested_tool.register_agent(&root.id, root_agent);
    controller
        .nested_tool
        .register_agent(&child.id, child_agent);

    let root_scope = AbiExecutionScope::root(&root.id);
    let child_scope = AbiExecutionScope::child(&root_scope, &child.id);
    let missing_scope = AbiExecutionScope::child(&root_scope, &missing.id);

    let root_out = call_service(
        &controller,
        generation,
        root_scope,
        SERVICE_NESTED_TOOL,
        "execute",
        json!({ "name": "echo", "arguments": { "msg": "hi" } }),
    )
    .await
    .unwrap();
    assert!(root_out.to_string().contains("root:hi"));

    let child_out = call_service(
        &controller,
        generation,
        child_scope,
        SERVICE_NESTED_TOOL,
        "execute",
        json!({ "name": "echo", "arguments": { "msg": "hi" } }),
    )
    .await
    .unwrap();
    assert!(child_out.to_string().contains("child:hi"));

    let missing_err = call_service(
        &controller,
        generation,
        missing_scope,
        SERVICE_NESTED_TOOL,
        "execute",
        json!({ "name": "echo", "arguments": { "msg": "hi" } }),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        missing_err,
        ServiceError::ServiceUnavailable { .. }
    ));
    assert_eq!(controller.nested_tool.nested_tool_records().len(), 2);
}

#[tokio::test]
async fn nested_tool_ignores_spoofed_json_depth_and_uses_active_parent_depth() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let root = store.create().unwrap();

    let adapter = Arc::new(StaticRustAdapter::new());
    let (ext, _events, _notify) = RecordingExtension::new(EXT_ID, all_caps());
    adapter.register(ext.clone());

    let controller = RuntimeExtensionController::builder(Arc::clone(&store))
        .with_adapter(adapter)
        .build();
    let generation = load_extension(&controller, ext, &root.id).await;

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let root_agent = Agent::builder(provider, "m")
        .tool(Arc::new(NamedEchoTool {
            name: "echo",
            tag: "root",
        }))
        .build();
    controller.nested_tool.register_agent(&root.id, root_agent);
    let root_scope = AbiExecutionScope::root(&root.id);

    // Simulate a parent tool already at depth 3 (limit is 4).
    controller.nested_tool.register_active_call("parent-3", 3);
    let err = call_service(
        &controller,
        generation,
        root_scope.clone(),
        SERVICE_NESTED_TOOL,
        "execute",
        json!({
            "name": "echo",
            "arguments": { "msg": "spoof" },
            "depth": 0,
            "options": { "parent_call_id": "parent-3", "depth": 0 }
        }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, ServiceError::InvalidParams(ref msg) if msg.contains("nested tool depth limit 4 exceeded at depth 4")),
        "unexpected error: {err:?}"
    );

    // Once unregistered, a fresh call proceeds at depth 1 (even if caller tries to pass depth=99).
    controller.nested_tool.unregister_active_call("parent-3");
    let ok = call_service(
        &controller,
        generation,
        root_scope,
        SERVICE_NESTED_TOOL,
        "execute",
        json!({
            "name": "echo",
            "arguments": { "msg": "ok" },
            "options": { "parent_call_id": "parent-3", "depth": 99 }
        }),
    )
    .await
    .unwrap();
    assert!(ok.to_string().contains("root:ok"));
}

#[tokio::test]
async fn session_control_queues_requests_and_aborts_active_turn() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let root = store.create().unwrap();

    let adapter = Arc::new(StaticRustAdapter::new());
    let (ext, _events, _notify) = RecordingExtension::new(EXT_ID, all_caps());
    adapter.register(ext.clone());

    let controller = RuntimeExtensionController::builder(Arc::clone(&store))
        .with_adapter(adapter)
        .build();
    let generation = load_extension(&controller, ext, &root.id).await;
    let scope = AbiExecutionScope::root(&root.id);

    let cancel = CancellationToken::new();
    controller
        .session_control
        .set_active_cancel(&root.id, cancel.clone());
    controller
        .admitter
        .begin_turn(&root.id, Some(cancel.clone()));

    let idle = call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_SESSION_CONTROL,
        "is_idle",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(idle["is_idle"], false);

    call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_SESSION_CONTROL,
        "compact",
        json!({ "instructions": "keep goals" }),
    )
    .await
    .unwrap();
    call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_SESSION_CONTROL,
        "fork",
        json!({ "entry_id": "e-1" }),
    )
    .await
    .unwrap();
    call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_SESSION_CONTROL,
        "navigate_tree",
        json!({ "entry_id": "e-2" }),
    )
    .await
    .unwrap();
    call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_SESSION_CONTROL,
        "rename",
        json!({ "title": "Sprint 4" }),
    )
    .await
    .unwrap();
    call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_SESSION_CONTROL,
        "abort",
        json!({}),
    )
    .await
    .unwrap();
    assert!(cancel.is_cancelled());

    let requests: Vec<SessionControlRequest> = controller
        .session_control
        .take_control_requests()
        .into_iter()
        .map(|q| q.request)
        .collect();
    assert_eq!(
        requests,
        vec![
            SessionControlRequest::Compact {
                instructions: Some("keep goals".to_string())
            },
            SessionControlRequest::Fork {
                entry_id: Some("e-1".to_string())
            },
            SessionControlRequest::NavigateTree {
                entry_id: "e-2".to_string()
            },
            SessionControlRequest::Rename {
                title: "Sprint 4".to_string()
            },
        ]
    );
}

#[tokio::test]
async fn ui_descriptors_interactive_show_wait_and_resources() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let root = store.create().unwrap();

    let mut values = BTreeMap::new();
    values.insert("answer".to_string(), json!("approved"));
    let broker = Arc::new(MockUiBroker::new().with_response(ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        values,
        action_id: None,
    }));

    let adapter = Arc::new(StaticRustAdapter::new());
    let (ext, _events, _notify) = RecordingExtension::new(EXT_ID, all_caps());
    adapter.register(ext.clone());

    let controller = RuntimeExtensionController::builder(Arc::clone(&store))
        .with_adapter(adapter)
        .with_ui_broker(broker.clone())
        .build();
    let generation = load_extension(&controller, ext, &root.id).await;
    let scope = AbiExecutionScope::root(&root.id);

    // Descriptor
    let descriptor = UiDescriptor {
        extension: EXT_ID.to_string(),
        id: "status".to_string(),
        slot: UiSlot::Status,
        text: "ready".to_string(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: Vec::new(),
    };
    call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_UI,
        "set_descriptor",
        json!({ "descriptor": descriptor }),
    )
    .await
    .unwrap();
    assert_eq!(controller.ui.descriptors_for_session(&root.id).len(), 1);

    // Interactive show + wait
    let document = UiDocument {
        title: Some("Confirm".to_string()),
        body: vec![UiNode::Text {
            text: "Proceed?".to_string(),
            link: None,
        }],
        actions: Vec::new(),
    };
    let handle = call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_UI,
        "show",
        json!({ "document": document }),
    )
    .await
    .unwrap();
    let response = call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_UI,
        "wait",
        json!({ "handle": handle }),
    )
    .await
    .unwrap();
    assert_eq!(response["action"], "submitted");
    assert_eq!(response["values"]["answer"], "approved");

    // Declare & withdraw ui:// resource owned by EXT_ID
    let uri = format!("ui://{EXT_ID}/panel");
    let declaration = UiResourceDeclaration {
        uri: uri.clone(),
        extension: EXT_ID.to_string(),
        title: Some("Panel".to_string()),
        fallback_text: "ok".to_string(),
        structured_content: None,
        csp: Default::default(),
        permissions: Vec::new(),
    };
    call_service(
        &controller,
        generation,
        scope.clone(),
        SERVICE_UI,
        "declare_resource",
        json!({ "declaration": declaration }),
    )
    .await
    .unwrap();
    assert_eq!(controller.ui.resources_for_session(&root.id).len(), 1);
    assert_eq!(broker.resources().len(), 1);

    call_service(
        &controller,
        generation,
        scope,
        SERVICE_UI,
        "withdraw_resource",
        json!({ "uri": uri }),
    )
    .await
    .unwrap();
    assert!(controller.ui.resources_for_session(&root.id).is_empty());
    assert!(broker.resources().is_empty());
}
