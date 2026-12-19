use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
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
        model: None,
        trigger: None,
        background_work: BackgroundWorkSummary::default(),
        host: BTreeMap::new(),
    }
}

fn context_with(
    id: &str,
    generation: Generation,
    clock: Arc<GenerationClock>,
    requires: &[&str],
) -> ExtensionContext {
    let manifest = manifest_with_requires(id, requires);
    let grant = CapabilityGrant::from_manifest(&manifest, &HostCapabilities::new()).unwrap();
    ExtensionContext::new(ExtensionId::new(id), generation, grant, clock)
}

struct RecordingBusHandler {
    label: String,
    fail: bool,
    log: Arc<Mutex<Vec<String>>>,
}

impl RecordingBusHandler {
    fn new(label: &str, fail: bool, log: &Arc<Mutex<Vec<String>>>) -> Arc<Self> {
        Arc::new(Self {
            label: label.to_string(),
            fail,
            log: Arc::clone(log),
        })
    }
}

#[async_trait]
impl BusHandler for RecordingBusHandler {
    async fn handle(
        &self,
        topic: &str,
        payload: &Value,
        scope: Option<&ExecutionScope>,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        let scope_id = scope.map(|scope| scope.session_id.as_str()).unwrap_or("-");
        self.log.lock().unwrap().push(format!(
            "{}:{}:{}:{}:{}",
            self.label,
            topic,
            payload,
            scope_id,
            ctx.extension_id()
        ));
        if self.fail {
            Err(LoomError::new(ErrorKind::Internal, "bus boom"))
        } else {
            Ok(())
        }
    }
}

type PublishRecord = (String, Generation, String, Value, Option<ExecutionScope>);

struct RecordingBusSink {
    publishes: Mutex<Vec<PublishRecord>>,
    fail: bool,
}

impl RecordingBusSink {
    fn new(fail: bool) -> Arc<Self> {
        Arc::new(Self {
            publishes: Mutex::new(Vec::new()),
            fail,
        })
    }
}

#[async_trait]
impl BusSink for RecordingBusSink {
    async fn publish(
        &self,
        extension_id: &str,
        generation: Generation,
        topic: &str,
        payload: Value,
        scope: Option<ExecutionScope>,
    ) -> Result<(), LoomError> {
        self.publishes.lock().unwrap().push((
            extension_id.to_string(),
            generation,
            topic.to_string(),
            payload,
            scope,
        ));
        if self.fail {
            Err(LoomError::new(ErrorKind::Internal, "publish failed"))
        } else {
            Ok(())
        }
    }
}

#[test]
fn bus_topic_validation() {
    for valid in [
        "a/b",
        "goal/state",
        "a/b/c",
        "ns-1/topic.name:part_2",
        "A/B.C/D:E-F_9",
    ] {
        validate_bus_topic(valid)
            .unwrap_or_else(|error| panic!("topic `{valid}` should be valid: {}", error.message));
    }
    for invalid in [
        "", "single", "/lead", "trail/", "a//b", "a/ b", "a/b c", "a/b\n", "a/b\t", "a/bé", "a/b?",
        "a/b\\c", "a/*b", "a/b\u{0}",
    ] {
        let error = validate_bus_topic(invalid).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "topic `{invalid}`");
        assert!(error.message.contains("topic"), "{}", error.message);
    }
}

#[test]
fn publish_bus_event_dispatches_exact_topic_in_order_and_swallows_errors() {
    futures::executor::block_on(async {
        let log = Arc::new(Mutex::new(Vec::new()));
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        {
            let mut api = builder
                .begin_extension("a", manifest_with_requires("a", &[EVENT_SUBSCRIBE]))
                .unwrap();
            api.subscribe_bus("goal/state", RecordingBusHandler::new("a1", true, &log))
                .unwrap();
            api.subscribe_bus("goal/state", RecordingBusHandler::new("a2", false, &log))
                .unwrap();
            api.subscribe_bus(
                "goal/state/sub",
                RecordingBusHandler::new("a3", false, &log),
            )
            .unwrap();
        }
        {
            let mut api = builder
                .begin_extension("b", manifest_with_requires("b", &[EVENT_SUBSCRIBE]))
                .unwrap();
            api.subscribe_bus("goal/state", RecordingBusHandler::new("b1", false, &log))
                .unwrap();
        }
        let snapshot = builder.finish();
        let payload = json!({ "v": 1 });
        let execution_scope = scope("s1", "main");
        publish_bus_event(&snapshot, "goal/state", &payload, Some(&execution_scope))
            .await
            .unwrap();
        assert_eq!(
            log.lock().unwrap().as_slice(),
            [
                "a1:goal/state:{\"v\":1}:s1:a",
                "a2:goal/state:{\"v\":1}:s1:a",
                "b1:goal/state:{\"v\":1}:s1:b",
            ]
        );

        publish_bus_event(&snapshot, "goal/other", &payload, None)
            .await
            .unwrap();
        assert_eq!(log.lock().unwrap().len(), 3);
        let error = publish_bus_event(&snapshot, "badtopic", &payload, None)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
    });
}

#[test]
fn bus_subscriptions_unregister_without_revealing_removed_handlers() {
    futures::executor::block_on(async {
        let log = Arc::new(Mutex::new(Vec::new()));
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        {
            let mut api = builder
                .begin_extension("a", manifest_with_requires("a", &[EVENT_SUBSCRIBE]))
                .unwrap();
            let first = api
                .subscribe_bus("ns/evt", RecordingBusHandler::new("first", false, &log))
                .unwrap();
            api.subscribe_bus("ns/evt", RecordingBusHandler::new("second", false, &log))
                .unwrap();
            api.unregister(first).unwrap();
        }
        let snapshot = builder.finish();
        publish_bus_event(&snapshot, "ns/evt", &json!(null), None)
            .await
            .unwrap();
        assert_eq!(log.lock().unwrap().as_slice(), ["second:ns/evt:null:-:a"]);
    });
}

#[test]
fn bus_subscription_requires_capability_valid_topic_and_current_generation() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension("denied", manifest_with_requires("denied", &[]))
            .unwrap();
        let error = api
            .subscribe_bus("ns/evt", RecordingBusHandler::new("denied", false, &log))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);
    }
    {
        let mut api = builder
            .begin_extension("bad", manifest_with_requires("bad", &[EVENT_SUBSCRIBE]))
            .unwrap();
        let error = api
            .subscribe_bus("not-valid", RecordingBusHandler::new("bad", false, &log))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
    }
    let snapshot = builder.finish();
    futures::executor::block_on(async {
        publish_bus_event(&snapshot, "ns/evt", &json!(null), None)
            .await
            .unwrap();
    });
    assert!(log.lock().unwrap().is_empty());

    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    let mut api = builder
        .begin_extension("stale", manifest_with_requires("stale", &[EVENT_SUBSCRIBE]))
        .unwrap();
    let handle = api
        .subscribe_bus("ns/evt", RecordingBusHandler::new("stale", false, &log))
        .unwrap();
    let _next = host.begin_generation();
    let error = api
        .subscribe_bus("ns/other", RecordingBusHandler::new("late", false, &log))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("stale extension generation"),
        "{}",
        error.message
    );
    let error = api.unregister(handle).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("stale extension generation"),
        "{}",
        error.message
    );
}

#[test]
fn context_publish_event_gates_capability_topic_sink_and_staleness() {
    futures::executor::block_on(async {
        let clock = Arc::new(GenerationClock::new(Generation::new(1)));
        let sink = RecordingBusSink::new(false);
        let denied =
            context_with("ext", Generation::new(1), clock.clone(), &[]).with_bus_sink(sink.clone());
        let error = denied
            .publish_event("ns/evt", json!(1), None)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Permission);

        let no_sink = context_with("ext", Generation::new(1), clock.clone(), &[EVENT_PUBLISH]);
        let error = no_sink
            .publish_event("ns/evt", json!(1), None)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("no bus sink"), "{}", error.message);

        let with_sink = context_with("ext", Generation::new(1), clock.clone(), &[EVENT_PUBLISH])
            .with_bus_sink(sink.clone());
        let error = with_sink
            .publish_event("invalid", json!(1), None)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(sink.publishes.lock().unwrap().is_empty());

        let stale = with_sink.clone();
        let _next = clock.begin_generation();
        let error = stale
            .publish_event("ns/evt", json!(1), None)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("stale extension generation"),
            "{}",
            error.message
        );
        assert!(sink.publishes.lock().unwrap().is_empty());
    });
}

#[test]
fn context_publish_event_forwards_payload_and_scope_fallback() {
    futures::executor::block_on(async {
        let clock = Arc::new(GenerationClock::new(Generation::new(1)));
        let sink = RecordingBusSink::new(false);
        let context = context_with("ext", Generation::new(1), clock.clone(), &[EVENT_PUBLISH])
            .with_bus_sink(sink.clone())
            .with_scope(scope("s-default", "a"));
        context
            .publish_event("goal/event", json!({ "n": 1 }), None)
            .await
            .unwrap();
        context
            .publish_event(
                "goal/event",
                json!({ "n": 2 }),
                Some(scope("s-override", "b")),
            )
            .await
            .unwrap();
        {
            let publishes = sink.publishes.lock().unwrap();
            assert_eq!(publishes.len(), 2);
            assert_eq!(publishes[0].0, "ext");
            assert_eq!(publishes[0].1, Generation::new(1));
            assert_eq!(publishes[0].2, "goal/event");
            assert_eq!(publishes[0].3, json!({ "n": 1 }));
            assert_eq!(publishes[0].4.as_ref().unwrap().session_id, "s-default");
            assert_eq!(publishes[1].4.as_ref().unwrap().session_id, "s-override");
        }

        let failing = RecordingBusSink::new(true);
        let context =
            context_with("ext", Generation::new(1), clock, &[EVENT_PUBLISH]).with_bus_sink(failing);
        let error = context
            .publish_event("goal/event", json!(1), None)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
    });
}

#[test]
fn host_attaches_bus_sink_to_contexts() {
    futures::executor::block_on(async {
        let sink = RecordingBusSink::new(false);
        let default_host = ExtensionHost::default();
        assert!(default_host.bus_sink().is_none());

        let host = ExtensionHost::default().with_bus_sink(sink.clone());
        assert!(host.bus_sink().is_some());
        let mut builder = host.begin_generation();
        {
            let api = builder
                .begin_extension("ext", manifest_with_requires("ext", &[EVENT_PUBLISH]))
                .unwrap();
            api.context()
                .publish_event("ns/evt", json!({ "a": 1 }), None)
                .await
                .unwrap();
        }
        let _snapshot = builder.finish();
        assert_eq!(sink.publishes.lock().unwrap().len(), 1);
    });
}
