use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use loom_core::{ContentBlock, ErrorKind, LoomError, Message, Role};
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
        host: BTreeMap::from([
            ("permission_mode".to_string(), json!("ask")),
            ("plan_mode".to_string(), json!(false)),
        ]),
    }
}

fn context(
    id: &str,
    generation: Generation,
    clock: Arc<GenerationClock>,
    requires: &[&str],
) -> Result<ExtensionContext, LoomError> {
    let host = HostCapabilities::new();
    let manifest = manifest_with_requires(id, requires);
    let grant = CapabilityGrant::from_manifest(&manifest, &host)?;
    Ok(ExtensionContext::new(
        ExtensionId::new(id),
        generation,
        grant,
        clock,
    ))
}

fn fresh_clock() -> Arc<GenerationClock> {
    Arc::new(GenerationClock::new(Generation::new(1)))
}

struct PlainSink {
    calls: Mutex<Vec<(String, Value)>>,
}

impl PlainSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
        })
    }
}

impl EntrySink for PlainSink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        let mut calls = self.calls.lock().unwrap();
        calls.push((namespace.to_string(), data));
        Ok(format!("plain-{}", calls.len()))
    }
}

struct FullSink {
    log: Mutex<Vec<String>>,
    reads: Mutex<Vec<ExtensionReadEntry>>,
    messages: Mutex<Vec<Message>>,
}

impl FullSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            log: Mutex::new(Vec::new()),
            reads: Mutex::new(Vec::new()),
            messages: Mutex::new(vec![Message::new(
                Role::User,
                vec![ContentBlock::text("hello")],
            )]),
        })
    }
}

impl EntrySink for FullSink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("append_entry:{namespace}:{data}"));
        Ok("legacy".to_string())
    }

    fn append_extension_entry(
        &self,
        extension: &str,
        namespace: &str,
        data: Value,
    ) -> Result<String, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("append_extension:{extension}:{namespace}:{data}"));
        Ok("custom-1".to_string())
    }

    fn append_state(
        &self,
        extension: &str,
        key: &str,
        value: Value,
        status: Option<ExtensionStateStatus>,
    ) -> Result<String, LoomError> {
        let status = status.map(|status| format!("{}:{}", status.level as u8, status.text));
        self.log.lock().unwrap().push(format!(
            "append_state:{extension}:{key}:{value}:{}",
            status.unwrap_or_default()
        ));
        Ok("state-1".to_string())
    }

    fn read_entries(
        &self,
        extension: &str,
        namespace: Option<&str>,
        after: Option<&str>,
    ) -> Result<Vec<ExtensionReadEntry>, LoomError> {
        self.log.lock().unwrap().push(format!(
            "read_entries:{extension}:{}:{}",
            namespace.unwrap_or("-"),
            after.unwrap_or("-")
        ));
        Ok(self.reads.lock().unwrap().clone())
    }

    fn session_messages(&self, extension: &str) -> Result<Vec<Message>, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("session_messages:{extension}"));
        Ok(self.messages.lock().unwrap().clone())
    }
}

struct TestInputSink {
    requests: Mutex<Vec<(String, Generation, RuntimeInputRequest)>>,
    flushes: AtomicUsize,
}

impl TestInputSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            flushes: AtomicUsize::new(0),
        })
    }
}

impl RuntimeInputSink for TestInputSink {
    fn request_input(
        &self,
        extension_id: &str,
        generation: Generation,
        request: RuntimeInputRequest,
    ) -> Result<String, LoomError> {
        let mut requests = self.requests.lock().unwrap();
        requests.push((extension_id.to_string(), generation, request));
        Ok(format!("request-{}", requests.len()))
    }

    fn flush(&self) {
        self.flushes.fetch_add(1, Ordering::SeqCst);
    }
}

struct TestModelSink {
    submitted: Mutex<Vec<(String, Generation, ModelCompleteRequest)>>,
    cancelled: Mutex<Vec<(String, Generation, String)>>,
}

impl TestModelSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            submitted: Mutex::new(Vec::new()),
            cancelled: Mutex::new(Vec::new()),
        })
    }
}

impl ModelJobSink for TestModelSink {
    fn submit_model_complete(
        &self,
        extension_id: &str,
        generation: Generation,
        request: ModelCompleteRequest,
    ) -> Result<String, LoomError> {
        let mut submitted = self.submitted.lock().unwrap();
        submitted.push((extension_id.to_string(), generation, request));
        Ok(format!("job-{}", submitted.len()))
    }

    fn cancel_job(
        &self,
        extension_id: &str,
        generation: Generation,
        job_id: &str,
    ) -> Result<bool, LoomError> {
        self.cancelled.lock().unwrap().push((
            extension_id.to_string(),
            generation,
            job_id.to_string(),
        ));
        Ok(job_id == "job-1")
    }
}

#[test]
fn new_capability_tokens_are_standard_and_supported() {
    assert_eq!(TURN_REQUEST, "turn:request");
    assert_eq!(SESSION_READ, "session:read");
    assert_eq!(MODEL_CALL, "model:call");
    assert_eq!(STATE_WRITE, "state:write");
    assert_eq!(EXTENSION_API_VERSION, 1);

    let host = HostCapabilities::new();
    for token in [TURN_REQUEST, SESSION_READ, MODEL_CALL, STATE_WRITE] {
        assert!(STANDARD_CAPABILITIES.contains(&token), "{token}");
        assert!(host.supports(token), "{token}");
    }
    let manifest = manifest_with_requires(
        "ext",
        &[TURN_REQUEST, SESSION_READ, MODEL_CALL, STATE_WRITE],
    );
    let grant = CapabilityGrant::from_manifest(&manifest, &host).unwrap();
    for token in [TURN_REQUEST, SESSION_READ, MODEL_CALL, STATE_WRITE] {
        grant.require(token).unwrap();
    }
}

#[test]
fn entry_sink_default_methods_delegate_or_fail_closed() {
    let sink = PlainSink::new();
    let id = sink
        .append_extension_entry("ext", "ns", json!({ "a": 1 }))
        .unwrap();
    assert_eq!(id, "plain-1");
    assert_eq!(sink.calls.lock().unwrap().len(), 1);
    assert_eq!(sink.calls.lock().unwrap()[0].0, "ns");

    for error in [
        sink.append_state("ext", "key", json!(1), None).unwrap_err(),
        sink.read_entries("ext", None, None).unwrap_err(),
        sink.session_messages("ext").unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("not supported"), "{}", error.message);
    }
}

#[test]
fn context_append_entry_uses_extension_entry_path_through_sink() {
    let sink = FullSink::new();
    let ctx = context("ext", Generation::new(1), fresh_clock(), &[SESSION_WRITE])
        .unwrap()
        .with_entry_sink(sink.clone());
    let id = ctx.append_entry("notes", json!({ "n": 1 })).unwrap();
    assert_eq!(id, "custom-1");
    assert_eq!(
        sink.log.lock().unwrap().as_slice(),
        ["append_extension:ext:notes:{\"n\":1}"]
    );

    // Compatibility sink that only implements append_entry still works.
    let plain = PlainSink::new();
    let ctx = context("ext", Generation::new(1), fresh_clock(), &[SESSION_WRITE])
        .unwrap()
        .with_entry_sink(plain.clone());
    assert_eq!(
        ctx.append_entry("notes", json!({ "n": 2 })).unwrap(),
        "plain-1"
    );
    assert_eq!(plain.calls.lock().unwrap()[0].0, "notes");
}

#[test]
fn context_state_read_and_session_messages_forward_to_sink() {
    let sink = FullSink::new();
    let clock = fresh_clock();
    let ctx = context(
        "ext",
        Generation::new(1),
        clock,
        &[STATE_WRITE, SESSION_READ],
    )
    .unwrap()
    .with_entry_sink(sink.clone());

    let status = ExtensionStateStatus {
        text: "working".to_string(),
        level: ExtensionStateLevel::Warning,
    };
    let id = ctx
        .append_state("goal", json!({ "active": true }), Some(status.clone()))
        .unwrap();
    assert_eq!(id, "state-1");

    let empty_key = ctx.append_state("", json!({}), None).unwrap_err();
    assert_eq!(empty_key.kind, ErrorKind::InvalidRequest);

    let entries = ctx.read_entries(Some("notes"), Some("state-1")).unwrap();
    assert!(entries.is_empty());
    sink.reads.lock().unwrap().push(ExtensionReadEntry::State {
        entry_id: "state-2".to_string(),
        key: "goal".to_string(),
        revision: 2,
        value: json!({ "active": true }),
        status: None,
    });
    let entries = ctx.read_entries(None, None).unwrap();
    assert_eq!(entries.len(), 1);

    let messages = ctx.session_messages().unwrap();
    assert_eq!(messages.len(), 1);

    let log = sink.log.lock().unwrap().clone();
    assert!(log[0].starts_with("append_state:ext:goal:"), "{log:?}");
    assert!(
        log.iter()
            .any(|entry| entry == "read_entries:ext:notes:state-1")
    );
    assert!(log.iter().any(|entry| entry == "read_entries:ext:-:-"));
    assert!(log.iter().any(|entry| entry == "session_messages:ext"));
}

#[test]
fn context_runtime_methods_require_capabilities_and_sinks() {
    let clock = fresh_clock();
    let input = RuntimeInputRequest::new(
        "manual",
        InputDelivery::Queue,
        "key-1",
        loom_core::AgentInput::text("continue"),
    );
    let model = ModelCompleteRequest {
        purpose: "verify".to_string(),
        system: None,
        messages: Vec::new(),
        max_tokens: None,
        idempotency_key: None,
    };

    let bare = context("ext", Generation::new(1), clock.clone(), &[]).unwrap();
    assert_eq!(
        bare.request_input(input.clone()).unwrap_err().kind,
        ErrorKind::Permission
    );
    assert_eq!(
        bare.append_state("k", json!(1), None).unwrap_err().kind,
        ErrorKind::Permission
    );
    assert_eq!(
        bare.read_entries(None, None).unwrap_err().kind,
        ErrorKind::Permission
    );
    assert_eq!(
        bare.session_messages().unwrap_err().kind,
        ErrorKind::Permission
    );
    assert_eq!(
        bare.model_complete(model.clone()).unwrap_err().kind,
        ErrorKind::Permission
    );
    assert_eq!(
        bare.cancel_model_job("job-1").unwrap_err().kind,
        ErrorKind::Permission
    );

    let allowed = context(
        "ext",
        Generation::new(1),
        clock,
        &[TURN_REQUEST, STATE_WRITE, SESSION_READ, MODEL_CALL],
    )
    .unwrap();
    for error in [
        allowed.request_input(input).unwrap_err(),
        allowed.append_state("k", json!(1), None).unwrap_err(),
        allowed.read_entries(None, None).unwrap_err(),
        allowed.session_messages().unwrap_err(),
        allowed.model_complete(model).unwrap_err(),
        allowed.cancel_model_job("job-1").unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("no "), "{}", error.message);
    }
}

#[test]
fn context_runtime_methods_reject_stale_generation() {
    let clock = fresh_clock();
    let ctx = context(
        "ext",
        Generation::new(1),
        clock.clone(),
        &[
            TURN_REQUEST,
            STATE_WRITE,
            SESSION_READ,
            MODEL_CALL,
            SESSION_WRITE,
        ],
    )
    .unwrap()
    .with_entry_sink(FullSink::new())
    .with_input_sink(TestInputSink::new())
    .with_model_job_sink(TestModelSink::new());
    let _next = clock.begin_generation();

    let input = RuntimeInputRequest::new(
        "manual",
        InputDelivery::StartIfIdle,
        "k",
        loom_core::AgentInput::text("go"),
    );
    let model = ModelCompleteRequest {
        purpose: "p".to_string(),
        system: None,
        messages: Vec::new(),
        max_tokens: None,
        idempotency_key: None,
    };
    for error in [
        ctx.append_entry("ns", json!({})).unwrap_err(),
        ctx.append_state("k", json!(1), None).unwrap_err(),
        ctx.read_entries(None, None).unwrap_err(),
        ctx.session_messages().unwrap_err(),
        ctx.request_input(input).unwrap_err(),
        ctx.model_complete(model).unwrap_err(),
        ctx.cancel_model_job("job").unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("stale extension generation"),
            "{}",
            error.message
        );
    }
}

#[test]
fn context_request_input_stamps_source_and_forwards() {
    let sink = TestInputSink::new();
    let ctx = context("goal", Generation::new(1), fresh_clock(), &[TURN_REQUEST])
        .unwrap()
        .with_input_sink(sink.clone());

    let mut spoofed = RuntimeInputRequest::new(
        "auto_continue",
        InputDelivery::StartIfIdle,
        "",
        loom_core::AgentInput::text("continue"),
    );
    spoofed.source = "extension:other".to_string();
    spoofed.visibility = InputVisibility::ModelOnly;
    let id = ctx.request_input(spoofed).unwrap();
    assert_eq!(id, "request-1");

    let requests = sink.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let (extension_id, generation, request) = &requests[0];
    assert_eq!(extension_id, "goal");
    assert_eq!(*generation, Generation::new(1));
    assert_eq!(request.source, "extension:goal");
    assert_eq!(request.trigger, "auto_continue");
    assert_eq!(request.delivery, InputDelivery::StartIfIdle);
    assert_eq!(request.visibility, InputVisibility::ModelOnly);
    // Empty idempotency keys are admitted or rejected later by the host.
    assert_eq!(request.idempotency_key, "");

    ctx.flush_runtime_inputs();
    ctx.flush_runtime_inputs();
    assert_eq!(sink.flushes.load(Ordering::SeqCst), 2);
    ctx.clone().flush_runtime_inputs();
    assert_eq!(sink.flushes.load(Ordering::SeqCst), 3);
}

#[test]
fn context_model_job_methods_validate_purpose_and_forward() {
    let sink = TestModelSink::new();
    let ctx = context("goal", Generation::new(1), fresh_clock(), &[MODEL_CALL])
        .unwrap()
        .with_model_job_sink(sink.clone());

    let empty = ctx
        .model_complete(ModelCompleteRequest {
            purpose: String::new(),
            system: None,
            messages: Vec::new(),
            max_tokens: None,
            idempotency_key: None,
        })
        .unwrap_err();
    assert_eq!(empty.kind, ErrorKind::InvalidRequest);

    let request = ModelCompleteRequest {
        purpose: "goal.verifier".to_string(),
        system: Some("verify".to_string()),
        messages: vec![Message::new(Role::User, vec![ContentBlock::text("check")])],
        max_tokens: Some(64),
        idempotency_key: Some("verify-1".to_string()),
    };
    assert_eq!(ctx.model_complete(request.clone()).unwrap(), "job-1");
    assert!(ctx.cancel_model_job("job-1").unwrap());
    assert!(!ctx.cancel_model_job("job-2").unwrap());

    let submitted = sink.submitted.lock().unwrap();
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0].0, "goal");
    assert_eq!(submitted[0].1, Generation::new(1));
    assert_eq!(submitted[0].2, request);
    let cancelled = sink.cancelled.lock().unwrap();
    assert_eq!(cancelled.len(), 2);
    assert_eq!(cancelled[0].2, "job-1");
}

#[test]
fn runtime_input_request_builders_and_serde() {
    let request = RuntimeInputRequest::new(
        "trigger",
        InputDelivery::Steer,
        "idem",
        loom_core::AgentInput::text("hi"),
    );
    assert_eq!(request.source, "");
    assert_eq!(request.visibility, InputVisibility::User);
    let request = request.with_visibility(InputVisibility::ModelOnly);
    assert_eq!(request.visibility, InputVisibility::ModelOnly);

    assert_eq!(
        serde_json::to_value(InputDelivery::StartIfIdle).unwrap(),
        "start_if_idle"
    );
    assert_eq!(serde_json::to_value(InputDelivery::Queue).unwrap(), "queue");
    assert_eq!(
        serde_json::to_value(InputOutcome::Refused).unwrap(),
        "refused"
    );
    assert_eq!(serde_json::to_value(InputRefusal::Busy).unwrap(), "busy");
    let host_refusal = InputRefusal::Host {
        code: "plan_mode".to_string(),
        message: "plan mode is active".to_string(),
    };
    let host_value = serde_json::to_value(&host_refusal).unwrap();
    assert_eq!(
        host_value,
        json!({ "host": { "code": "plan_mode", "message": "plan mode is active" } })
    );
    assert_eq!(
        serde_json::from_value::<InputRefusal>(host_value).unwrap(),
        host_refusal
    );
    assert_ne!(host_refusal, InputRefusal::InvalidInput);
    assert_eq!(
        serde_json::to_value(AgentKind::Subagent).unwrap(),
        "subagent"
    );
    assert_eq!(
        serde_json::to_value(ExtensionStateLevel::Success).unwrap(),
        "success"
    );
    assert_eq!(
        serde_json::to_value(ModelJobStatus::Cancelled).unwrap(),
        "cancelled"
    );

    let default_scope = ExecutionScope {
        session_id: "s".to_string(),
        agent_id: "a".to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: None,
        trigger: None,
        background_work: BackgroundWorkSummary::default(),
        host: BTreeMap::new(),
    };
    let default_value = serde_json::to_value(&default_scope).unwrap();
    assert!(default_value.get("parent_session_id").is_none());
    assert!(default_value.get("model").is_none());
    assert!(default_value.get("host").is_none());
    assert_eq!(default_value["agent_kind"], "main");
    assert_eq!(
        serde_json::from_value::<ExecutionScope>(default_value).unwrap(),
        default_scope
    );

    let with_host = scope("s", "a").with_host("custom", json!({ "n": 1 }));
    assert_eq!(with_host.host_str("permission_mode"), Some("ask"));
    assert_eq!(with_host.host_bool("plan_mode"), Some(false));
    assert_eq!(with_host.host_value("custom"), Some(&json!({ "n": 1 })));
    let mut inserted = default_scope.clone();
    inserted.insert_host("flag", true);
    assert_eq!(inserted.host_bool("flag"), Some(true));
    assert_eq!(inserted.host_value("missing"), None);
    let host_value = serde_json::to_value(&with_host).unwrap();
    assert_eq!(host_value["host"]["permission_mode"], "ask");
    assert!(host_value.get("permission_mode").is_none());
    assert!(host_value.get("plan_mode").is_none());
    assert_eq!(
        serde_json::from_value::<ExecutionScope>(host_value).unwrap(),
        with_host
    );

    let roundtrip: RuntimeInputRequest =
        serde_json::from_value(serde_json::to_value(&request).unwrap()).unwrap();
    assert_eq!(roundtrip, request);
}

#[test]
fn context_scoped_clone_replaces_only_scope() {
    let sink = FullSink::new();
    let input = TestInputSink::new();
    let model = TestModelSink::new();
    let ctx = context(
        "ext",
        Generation::new(1),
        fresh_clock(),
        &[SESSION_WRITE, TURN_REQUEST, MODEL_CALL],
    )
    .unwrap()
    .with_entry_sink(sink.clone())
    .with_input_sink(input.clone())
    .with_model_job_sink(model.clone())
    .with_config(json!({ "k": 1 }))
    .with_scope(scope("s0", "a0"));

    let scoped = ctx.scoped(scope("s1", "a1"));
    assert_eq!(scoped.extension_id(), ctx.extension_id());
    assert_eq!(scoped.generation(), ctx.generation());
    assert_eq!(scoped.capabilities(), ctx.capabilities());
    assert_eq!(scoped.config(), Some(&json!({ "k": 1 })));
    assert_eq!(scoped.scope().unwrap().session_id, "s1");
    assert_eq!(ctx.scope().unwrap().session_id, "s0");
    assert!(scoped.input_sink().is_some());
    assert!(scoped.model_job_sink().is_some());
    assert!(scoped.entry_sink().is_some());
    scoped.append_entry("ns", json!({})).unwrap();
    scoped
        .request_input(RuntimeInputRequest::new(
            "t",
            InputDelivery::Queue,
            "k",
            loom_core::AgentInput::text("x"),
        ))
        .unwrap();
    assert_eq!(sink.log.lock().unwrap().len(), 1);
    assert_eq!(input.requests.lock().unwrap().len(), 1);
    let _ = model;
}

#[test]
fn loom_ext_does_not_depend_on_loom_subagent() {
    let cargo = include_str!("../Cargo.toml");
    assert!(
        !cargo.contains("loom-subagent"),
        "loom-ext must stay independent of loom-subagent"
    );
}
