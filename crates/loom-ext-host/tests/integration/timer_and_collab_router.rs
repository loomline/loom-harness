use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::CancellationToken;
use loom_ext::abi::{
    ARTIFACTS_READ, ARTIFACTS_WRITE, AbiExecutionScope, BOARD_READ, BOARD_WRITE, HostServiceRouter,
    LifecycleEvent, SERVICE_ARTIFACTS, SERVICE_BOARD, SERVICE_SESSION_CONTROL, SERVICE_SUBAGENT,
    SERVICE_TIMER, SESSION_CONTROL, SESSION_HANDOFF, SUBAGENT_CONTROL, ServiceCall, ServiceError,
    ServiceHandler, TIMER_SCHEDULE,
};
use loom_ext_host::{LazyTimerService, ScheduleTimerRequest, ScopedServiceRouter};
use serde_json::{Value, json};

struct StubService {
    name: &'static str,
}

#[async_trait]
impl ServiceHandler for StubService {
    fn service_name(&self) -> &str {
        self.name
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        // Deliberately return None to prove ScopedServiceRouter enforces
        // canonical capability mappings centrally.
        None
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        Ok(json!({ "service": self.name, "method": call.method }))
    }
}

fn grants(entries: &[(&str, &[&str])]) -> HashMap<String, BTreeSet<String>> {
    entries
        .iter()
        .map(|(ext, caps)| {
            (
                (*ext).to_string(),
                caps.iter().map(|c| (*c).to_string()).collect(),
            )
        })
        .collect()
}

#[tokio::test]
async fn lazy_timer_service_resets_watchdog_fires_and_cancels_on_gen_and_session() {
    let timer = Arc::new(LazyTimerService::new());
    type FiredEvent = (String, String, Value, String);
    let fired: Arc<Mutex<Vec<FiredEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let fired_clone = Arc::clone(&fired);
    timer.set_sink(Some(Arc::new(move |event, scope| {
        let fired_clone = Arc::clone(&fired_clone);
        Box::pin(async move {
            if let LifecycleEvent::TimerFired {
                timer_id,
                tag,
                payload,
            } = event
            {
                fired_clone
                    .lock()
                    .unwrap()
                    .push((timer_id, tag, payload, scope.session_id));
            }
        })
    })));

    assert_eq!(timer.active_count(), 0);

    let root_scope = AbiExecutionScope::root("sess-1");
    let tid = timer
        .schedule(ScheduleTimerRequest {
            extension_id: "ext-a".to_string(),
            generation: 1,
            scope: root_scope.clone(),
            tag: "watchdog".to_string(),
            delay_ms: 45,
            interval_ms: None,
            payload: json!({ "check": 1 }),
        })
        .unwrap();
    assert_eq!(timer.active_count(), 1);
    assert_eq!(timer.list_timers("ext-a", "sess-1").len(), 1);

    // Reset before it fires so it does not trigger early.
    tokio::time::sleep(Duration::from_millis(25)).await;
    timer.reset("ext-a", "sess-1", &tid, Some(60)).unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        fired.lock().unwrap().is_empty(),
        "reset watchdog must not have fired yet"
    );

    // Now let it fire.
    tokio::time::sleep(Duration::from_millis(70)).await;
    {
        let events = fired.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, tid);
        assert_eq!(events[0].1, "watchdog");
        assert_eq!(events[0].2, json!({ "check": 1 }));
        assert_eq!(events[0].3, "sess-1");
    }
    assert_eq!(timer.active_count(), 0);

    // Cancel on generation reload.
    let gen_timer = timer
        .schedule(ScheduleTimerRequest {
            extension_id: "ext-a".to_string(),
            generation: 1,
            scope: root_scope.clone(),
            tag: "gen-watch".to_string(),
            delay_ms: 60,
            interval_ms: None,
            payload: json!({}),
        })
        .unwrap();
    assert_eq!(timer.cancel_generation(1), 1);
    assert_eq!(timer.active_count(), 0);

    // Cancel on session shutdown.
    let _sess_timer = timer
        .schedule(ScheduleTimerRequest {
            extension_id: "ext-a".to_string(),
            generation: 2,
            scope: AbiExecutionScope::root("sess-2"),
            tag: "sess-watch".to_string(),
            delay_ms: 60,
            interval_ms: None,
            payload: json!({}),
        })
        .unwrap();
    assert_eq!(timer.cancel_session("sess-2"), 1);
    assert_eq!(timer.active_count(), 0);

    tokio::time::sleep(Duration::from_millis(90)).await;
    assert_eq!(
        fired.lock().unwrap().len(),
        1,
        "cancelled timer {gen_timer} and session timer must never fire"
    );
}

#[tokio::test]
async fn router_enforces_capabilities_scope_policy_and_generation_for_collab_services() {
    let router = ScopedServiceRouter::new();
    for name in [
        SERVICE_SUBAGENT,
        SERVICE_BOARD,
        SERVICE_TIMER,
        SERVICE_ARTIFACTS,
        SERVICE_SESSION_CONTROL,
    ] {
        router.register_service(Arc::new(StubService { name }));
    }

    router.sync_generation(
        2,
        grants(&[
            ("reader", &[BOARD_READ, ARTIFACTS_READ]),
            (
                "writer",
                &[
                    BOARD_READ,
                    BOARD_WRITE,
                    ARTIFACTS_READ,
                    ARTIFACTS_WRITE,
                    SUBAGENT_CONTROL,
                    TIMER_SCHEDULE,
                    SESSION_CONTROL,
                    SESSION_HANDOFF,
                ],
            ),
        ]),
    );

    let root = AbiExecutionScope::root("s1");
    let child = AbiExecutionScope::child(&root, "s1-child");

    // Stale generation is always rejected.
    let stale = router
        .invoke(ServiceCall::new(
            "writer",
            1,
            root.clone(),
            CancellationToken::new(),
            SERVICE_BOARD,
            "post",
            json!({}),
        ))
        .await;
    assert_eq!(
        stale,
        Err(ServiceError::StaleGeneration {
            expected: 2,
            actual: 1
        })
    );

    // Reader can read board & artifacts, denied writes/subagent/timer/handoff.
    assert!(
        router
            .invoke(ServiceCall::new(
                "reader",
                2,
                root.clone(),
                CancellationToken::new(),
                SERVICE_BOARD,
                "list",
                json!({}),
            ))
            .await
            .is_ok()
    );
    assert_eq!(
        router
            .invoke(ServiceCall::new(
                "reader",
                2,
                root.clone(),
                CancellationToken::new(),
                SERVICE_BOARD,
                "post",
                json!({}),
            ))
            .await,
        Err(ServiceError::CapabilityDenied {
            capability: BOARD_WRITE.to_string()
        })
    );
    assert_eq!(
        router
            .invoke(ServiceCall::new(
                "reader",
                2,
                root.clone(),
                CancellationToken::new(),
                SERVICE_ARTIFACTS,
                "put",
                json!({}),
            ))
            .await,
        Err(ServiceError::CapabilityDenied {
            capability: ARTIFACTS_WRITE.to_string()
        })
    );
    assert_eq!(
        router
            .invoke(ServiceCall::new(
                "reader",
                2,
                root.clone(),
                CancellationToken::new(),
                SERVICE_SUBAGENT,
                "spawn",
                json!({}),
            ))
            .await,
        Err(ServiceError::CapabilityDenied {
            capability: SUBAGENT_CONTROL.to_string()
        })
    );
    assert_eq!(
        router
            .invoke(ServiceCall::new(
                "reader",
                2,
                root.clone(),
                CancellationToken::new(),
                SERVICE_TIMER,
                "schedule",
                json!({}),
            ))
            .await,
        Err(ServiceError::CapabilityDenied {
            capability: TIMER_SCHEDULE.to_string()
        })
    );
    assert_eq!(
        router
            .invoke(ServiceCall::new(
                "reader",
                2,
                root.clone(),
                CancellationToken::new(),
                SERVICE_SESSION_CONTROL,
                "handoff",
                json!({}),
            ))
            .await,
        Err(ServiceError::CapabilityDenied {
            capability: SESSION_HANDOFF.to_string()
        })
    );

    // Child scope allows board/artifacts, denies timer/session:handoff.
    assert!(
        router
            .invoke(ServiceCall::new(
                "writer",
                2,
                child.clone(),
                CancellationToken::new(),
                SERVICE_BOARD,
                "post",
                json!({}),
            ))
            .await
            .is_ok()
    );
    assert!(
        router
            .invoke(ServiceCall::new(
                "writer",
                2,
                child.clone(),
                CancellationToken::new(),
                SERVICE_ARTIFACTS,
                "put",
                json!({}),
            ))
            .await
            .is_ok()
    );
    assert!(matches!(
        router
            .invoke(ServiceCall::new(
                "writer",
                2,
                child.clone(),
                CancellationToken::new(),
                SERVICE_TIMER,
                "schedule",
                json!({}),
            ))
            .await,
        Err(ServiceError::ScopeDenied { capability, .. }) if capability == TIMER_SCHEDULE
    ));
    assert!(matches!(
        router
            .invoke(ServiceCall::new(
                "writer",
                2,
                child,
                CancellationToken::new(),
                SERVICE_SESSION_CONTROL,
                "handoff",
                json!({}),
            ))
            .await,
        Err(ServiceError::ScopeDenied { capability, .. }) if capability == SESSION_HANDOFF
    ));

    // Root writer succeeds for handoff and timer.
    assert!(
        router
            .invoke(ServiceCall::new(
                "writer",
                2,
                root.clone(),
                CancellationToken::new(),
                SERVICE_SESSION_CONTROL,
                "handoff",
                json!({}),
            ))
            .await
            .is_ok()
    );
    assert!(
        router
            .invoke(ServiceCall::new(
                "writer",
                2,
                root,
                CancellationToken::new(),
                SERVICE_TIMER,
                "schedule",
                json!({}),
            ))
            .await
            .is_ok()
    );
}
