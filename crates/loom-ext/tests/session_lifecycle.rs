use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use loom_ext::*;
use serde_json::json;

mod support;
use support::*;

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

fn mutation_kind(mutation: &SessionMutation) -> &'static str {
    match mutation {
        SessionMutation::Switch { .. } => "switch",
        SessionMutation::Fork { .. } => "fork",
        SessionMutation::Tree { .. } => "tree",
    }
}

struct LoggingMutationHandler {
    label: String,
    decision: SessionMutationDecision,
    error: Option<LoomError>,
    log: Arc<Mutex<Vec<String>>>,
}

impl LoggingMutationHandler {
    fn new(
        label: &str,
        decision: SessionMutationDecision,
        log: &Arc<Mutex<Vec<String>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            label: label.to_string(),
            decision,
            error: None,
            log: Arc::clone(log),
        })
    }

    fn failing(label: &str, error: LoomError, log: &Arc<Mutex<Vec<String>>>) -> Arc<Self> {
        Arc::new(Self {
            label: label.to_string(),
            decision: SessionMutationDecision::Continue,
            error: Some(error),
            log: Arc::clone(log),
        })
    }
}

#[async_trait]
impl SessionMutationHandler for LoggingMutationHandler {
    async fn before_mutation(
        &self,
        mutation: &SessionMutation,
        ctx: &ExtensionContext,
    ) -> Result<SessionMutationDecision, LoomError> {
        self.log.lock().unwrap().push(format!(
            "{}:{}:{}:g{}",
            self.label,
            mutation_kind(mutation),
            ctx.extension_id(),
            ctx.generation()
        ));
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        Ok(self.decision.clone())
    }
}

#[test]
fn session_mutation_serde_tags() {
    let switch = SessionMutation::Switch {
        target_entry_id: "e1".to_string(),
    };
    let value = serde_json::to_value(&switch).unwrap();
    assert_eq!(value, json!({ "type": "switch", "target_entry_id": "e1" }));
    assert_eq!(
        serde_json::from_value::<SessionMutation>(value).unwrap(),
        switch
    );

    let fork = SessionMutation::Fork {
        from_entry_id: "e0".to_string(),
    };
    assert_eq!(
        serde_json::to_value(&fork).unwrap(),
        json!({ "type": "fork", "from_entry_id": "e0" })
    );

    let tree = SessionMutation::Tree {
        target_entry_id: "e2".to_string(),
    };
    assert_eq!(
        serde_json::to_value(&tree).unwrap(),
        json!({ "type": "tree", "target_entry_id": "e2" })
    );
    assert_eq!(
        SessionMutationDecision::Continue,
        SessionMutationDecision::Continue
    );
    assert_eq!(
        SessionMutationDecision::Veto("no".to_string()),
        SessionMutationDecision::Veto("no".to_string())
    );
}

#[test]
fn session_mutation_handlers_run_in_registration_order() {
    futures::executor::block_on(async {
        let log = Arc::new(Mutex::new(Vec::new()));
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        {
            let mut api = builder
                .begin_extension("a", manifest_with_requires("a", &[HOOK_REGISTER]))
                .unwrap();
            api.on_session_mutation(LoggingMutationHandler::new(
                "a",
                SessionMutationDecision::Continue,
                &log,
            ))
            .unwrap();
        }
        {
            let mut api = builder
                .begin_extension("b", manifest_with_requires("b", &[HOOK_REGISTER]))
                .unwrap();
            api.on_session_mutation(LoggingMutationHandler::new(
                "b",
                SessionMutationDecision::Continue,
                &log,
            ))
            .unwrap();
        }
        let snapshot = builder.finish();
        let handlers = snapshot.session_mutation_handlers();
        assert_eq!(handlers.len(), 2);
        assert_eq!(handlers[0].1.extension_id().as_str(), "a");
        assert_eq!(handlers[1].1.extension_id().as_str(), "b");

        let mutation = SessionMutation::Switch {
            target_entry_id: "e1".to_string(),
        };
        check_session_mutation(&snapshot, &mutation).await.unwrap();
        assert_eq!(
            log.lock().unwrap().as_slice(),
            ["a:switch:a:g1", "b:switch:b:g1"]
        );
    });
}

#[test]
fn session_mutation_veto_and_handler_error_fail_closed() {
    futures::executor::block_on(async {
        let log = Arc::new(Mutex::new(Vec::new()));
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        {
            let mut api = builder
                .begin_extension("a", manifest_with_requires("a", &[HOOK_REGISTER]))
                .unwrap();
            api.on_session_mutation(LoggingMutationHandler::new(
                "a",
                SessionMutationDecision::Veto("not now".to_string()),
                &log,
            ))
            .unwrap();
        }
        {
            let mut api = builder
                .begin_extension("b", manifest_with_requires("b", &[HOOK_REGISTER]))
                .unwrap();
            api.on_session_mutation(LoggingMutationHandler::new(
                "b",
                SessionMutationDecision::Continue,
                &log,
            ))
            .unwrap();
        }
        let snapshot = builder.finish();
        let error = check_session_mutation(
            &snapshot,
            &SessionMutation::Fork {
                from_entry_id: "e0".to_string(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(error.message.contains("veto"), "{}", error.message);
        assert!(error.message.contains("`a`"), "{}", error.message);
        assert!(error.message.contains("not now"), "{}", error.message);
        assert_eq!(log.lock().unwrap().len(), 1);

        let log = Arc::new(Mutex::new(Vec::new()));
        let host = ExtensionHost::default();
        let mut builder = host.begin_generation();
        {
            let mut api = builder
                .begin_extension("a", manifest_with_requires("a", &[HOOK_REGISTER]))
                .unwrap();
            api.on_session_mutation(LoggingMutationHandler::failing(
                "a",
                LoomError::new(ErrorKind::Internal, "boom"),
                &log,
            ))
            .unwrap();
        }
        {
            let mut api = builder
                .begin_extension("b", manifest_with_requires("b", &[HOOK_REGISTER]))
                .unwrap();
            api.on_session_mutation(LoggingMutationHandler::new(
                "b",
                SessionMutationDecision::Continue,
                &log,
            ))
            .unwrap();
        }
        let snapshot = builder.finish();
        let error = check_session_mutation(
            &snapshot,
            &SessionMutation::Tree {
                target_entry_id: "e2".to_string(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(error.message.contains("veto"), "{}", error.message);
        assert!(error.message.contains("`a`"), "{}", error.message);
        assert!(error.message.contains("boom"), "{}", error.message);
        assert_eq!(log.lock().unwrap().len(), 1);
    });
}

#[test]
fn session_mutation_registration_gates_capability_staleness_and_unregister() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    let mut denied = builder
        .begin_extension("denied", manifest_with_requires("denied", &[]))
        .unwrap();
    let error = denied
        .on_session_mutation(LoggingMutationHandler::new(
            "denied",
            SessionMutationDecision::Continue,
            &log,
        ))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Permission);
    drop(denied);

    let mut api = builder
        .begin_extension("ext", manifest_with_requires("ext", &[HOOK_REGISTER]))
        .unwrap();
    let first = api
        .on_session_mutation(LoggingMutationHandler::new(
            "first",
            SessionMutationDecision::Continue,
            &log,
        ))
        .unwrap();
    api.on_session_mutation(LoggingMutationHandler::new(
        "second",
        SessionMutationDecision::Continue,
        &log,
    ))
    .unwrap();
    api.unregister(first).unwrap();
    drop(api);
    let snapshot = builder.finish();
    let handlers = snapshot.session_mutation_handlers();
    assert_eq!(handlers.len(), 1);
    assert_eq!(handlers[0].1.extension_id().as_str(), "ext");

    let host = ExtensionHost::default();
    let mut builder = host.begin_generation();
    let mut api = builder
        .begin_extension("ext", manifest_with_requires("ext", &[HOOK_REGISTER]))
        .unwrap();
    let handle = api
        .on_session_mutation(LoggingMutationHandler::new(
            "stale",
            SessionMutationDecision::Continue,
            &log,
        ))
        .unwrap();
    let _next = host.begin_generation();
    let error = api
        .on_session_mutation(LoggingMutationHandler::new(
            "late",
            SessionMutationDecision::Continue,
            &log,
        ))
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

struct RecordingSessionControlSink {
    idle: bool,
    wait_result: bool,
    calls: Mutex<Vec<String>>,
}

impl RecordingSessionControlSink {
    fn new(idle: bool, wait_result: bool) -> Arc<Self> {
        Arc::new(Self {
            idle,
            wait_result,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl SessionControlSink for RecordingSessionControlSink {
    fn is_idle(&self) -> bool {
        self.calls.lock().unwrap().push("is_idle".to_string());
        self.idle
    }

    fn wait_for_idle(&self, timeout: Duration) -> bool {
        self.calls
            .lock()
            .unwrap()
            .push(format!("wait:{}", timeout.as_millis()));
        self.wait_result
    }

    fn abort(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("abort:{extension}:g{}", generation.get()));
        Ok(())
    }

    fn compact(
        &self,
        extension: &str,
        generation: Generation,
        instructions: Option<&str>,
    ) -> Result<(), LoomError> {
        self.calls.lock().unwrap().push(format!(
            "compact:{extension}:g{}:{}",
            generation.get(),
            instructions.unwrap_or("-")
        ));
        Ok(())
    }

    fn fork(
        &self,
        extension: &str,
        generation: Generation,
        entry_id: Option<&str>,
    ) -> Result<(), LoomError> {
        self.calls.lock().unwrap().push(format!(
            "fork:{extension}:g{}:{}",
            generation.get(),
            entry_id.unwrap_or("-")
        ));
        Ok(())
    }

    fn switch_session(
        &self,
        extension: &str,
        generation: Generation,
        session_id: &str,
    ) -> Result<(), LoomError> {
        self.calls.lock().unwrap().push(format!(
            "switch:{extension}:g{}:{session_id}",
            generation.get()
        ));
        Ok(())
    }

    fn navigate_tree(
        &self,
        extension: &str,
        generation: Generation,
        entry_id: &str,
    ) -> Result<(), LoomError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("tree:{extension}:g{}:{entry_id}", generation.get()));
        Ok(())
    }

    fn reload(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("reload:{extension}:g{}", generation.get()));
        Ok(())
    }

    fn shutdown(&self, extension: &str, generation: Generation) -> Result<(), LoomError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("shutdown:{extension}:g{}", generation.get()));
        Ok(())
    }
}

struct DefaultSessionControlSink;

impl SessionControlSink for DefaultSessionControlSink {}

#[test]
fn default_session_control_sink_methods_fail_closed() {
    let sink = DefaultSessionControlSink;
    assert!(!sink.is_idle());
    assert!(!sink.wait_for_idle(Duration::from_millis(1)));
    let generation = Generation::new(1);
    for error in [
        sink.abort("ext", generation).unwrap_err(),
        sink.compact("ext", generation, None).unwrap_err(),
        sink.fork("ext", generation, None).unwrap_err(),
        sink.switch_session("ext", generation, "s").unwrap_err(),
        sink.navigate_tree("ext", generation, "e").unwrap_err(),
        sink.reload("ext", generation).unwrap_err(),
        sink.shutdown("ext", generation).unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains("not supported"), "{}", error.message);
    }
}

#[test]
fn guarded_session_ops_forward_to_sink_and_validate_arguments() {
    let clock = Arc::new(GenerationClock::new(Generation::new(1)));
    let sink = RecordingSessionControlSink::new(true, true);
    let context = context_with("ext", Generation::new(1), clock, &[SESSION_CONTROL])
        .with_session_control_sink(sink.clone());

    assert!(context.is_idle().unwrap());
    assert!(context.wait_for_idle(None).unwrap());
    assert!(context.wait_for_idle(Some(250)).unwrap());
    context.abort().unwrap();
    context.compact(Some("summarize")).unwrap();
    context.compact(None).unwrap();
    context.fork(Some("entry-1")).unwrap();
    context.fork(None).unwrap();
    context.switch_session("session-2").unwrap();
    context.navigate_tree("entry-9").unwrap();
    context.reload().unwrap();
    context.shutdown().unwrap();
    assert_eq!(
        sink.calls(),
        [
            "is_idle",
            "wait:5000",
            "wait:250",
            "abort:ext:g1",
            "compact:ext:g1:summarize",
            "compact:ext:g1:-",
            "fork:ext:g1:entry-1",
            "fork:ext:g1:-",
            "switch:ext:g1:session-2",
            "tree:ext:g1:entry-9",
            "reload:ext:g1",
            "shutdown:ext:g1",
        ]
    );

    for error in [
        context.switch_session("").unwrap_err(),
        context.navigate_tree("").unwrap_err(),
        context.fork(Some("")).unwrap_err(),
        context.compact(Some("")).unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
    }
    assert_eq!(sink.calls().len(), 12);
}

#[test]
fn guarded_session_ops_gate_capability_sink_and_staleness() {
    let clock = Arc::new(GenerationClock::new(Generation::new(1)));
    let sink = RecordingSessionControlSink::new(true, true);
    let denied = context_with("ext", Generation::new(1), clock.clone(), &[])
        .with_session_control_sink(sink.clone());
    for error in [
        denied.is_idle().unwrap_err(),
        denied.wait_for_idle(Some(1)).unwrap_err(),
        denied.abort().unwrap_err(),
        denied.compact(None).unwrap_err(),
        denied.fork(None).unwrap_err(),
        denied.switch_session("s").unwrap_err(),
        denied.navigate_tree("e").unwrap_err(),
        denied.reload().unwrap_err(),
        denied.shutdown().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Permission);
    }
    assert!(sink.calls().is_empty());

    let no_sink = context_with("ext", Generation::new(1), clock.clone(), &[SESSION_CONTROL]);
    for error in [
        no_sink.is_idle().unwrap_err(),
        no_sink.wait_for_idle(None).unwrap_err(),
        no_sink.abort().unwrap_err(),
        no_sink.compact(None).unwrap_err(),
        no_sink.fork(None).unwrap_err(),
        no_sink.switch_session("s").unwrap_err(),
        no_sink.navigate_tree("e").unwrap_err(),
        no_sink.reload().unwrap_err(),
        no_sink.shutdown().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(
            error.message.contains("no session control sink"),
            "{}",
            error.message
        );
    }

    let stale = context_with("ext", Generation::new(1), clock.clone(), &[SESSION_CONTROL])
        .with_session_control_sink(sink.clone());
    let _next = clock.begin_generation();
    for error in [
        stale.is_idle().unwrap_err(),
        stale.wait_for_idle(None).unwrap_err(),
        stale.abort().unwrap_err(),
        stale.compact(None).unwrap_err(),
        stale.fork(None).unwrap_err(),
        stale.switch_session("s").unwrap_err(),
        stale.navigate_tree("e").unwrap_err(),
        stale.reload().unwrap_err(),
        stale.shutdown().unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("stale extension generation"),
            "{}",
            error.message
        );
    }
    assert!(sink.calls().is_empty());
}

#[test]
fn host_attaches_session_control_sink_to_contexts() {
    let sink = RecordingSessionControlSink::new(true, false);
    let default_host = ExtensionHost::default();
    assert!(default_host.session_control_sink().is_none());

    let host = ExtensionHost::default().with_session_control_sink(sink.clone());
    assert!(host.session_control_sink().is_some());
    let mut builder = host.begin_generation();
    {
        let api = builder
            .begin_extension("ext", manifest_with_requires("ext", &[SESSION_CONTROL]))
            .unwrap();
        assert!(api.context().is_idle().unwrap());
        assert!(!api.context().wait_for_idle(Some(10)).unwrap());
        api.context().abort().unwrap();
    }
    let snapshot = builder.publish().unwrap();
    assert_eq!(snapshot.generation(), Generation::new(1));
    assert_eq!(sink.calls(), ["is_idle", "wait:10", "abort:ext:g1"]);
}
