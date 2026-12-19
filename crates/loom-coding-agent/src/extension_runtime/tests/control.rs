//! Unit tests for idle detection, abort, and session control queuing.

use std::sync::Arc;
use std::time::Duration;

use loom_core::{AgentInput, CancellationToken, ErrorKind};
use loom_ext::{
    BackgroundWorkSummary, Generation, InputDelivery, RuntimeInputRequest, RuntimeInputSink,
    SessionControlSink,
};

use crate::extension_runtime::SessionControlRequest;

use super::default_fixture;

#[test]
fn is_idle_tracks_turn_and_pending_state() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    assert!(runtime.is_idle());

    runtime.begin_turn();
    assert!(!runtime.is_idle());
    assert!(!runtime.wait_for_idle(Duration::from_millis(30)));

    runtime.finish_turn(false);
    assert!(runtime.is_idle());
    assert!(runtime.wait_for_idle(Duration::ZERO));

    let request = RuntimeInputRequest::new(
        "reason",
        InputDelivery::Queue,
        "key",
        AgentInput::text("queued"),
    );
    runtime
        .request_input("ext", fixture.generation, request)
        .unwrap();
    assert!(!runtime.is_idle(), "pending requests block idle");
    runtime.flush_inner();
    assert!(!runtime.is_idle(), "queued wakes block idle");

    let background = default_fixture();
    let runtime = &background.runtime;
    assert!(runtime.is_idle());
    runtime.set_background_source(Some(Arc::new(|| BackgroundWorkSummary {
        active: 1,
        queued: 0,
    })));
    assert!(!runtime.is_idle(), "active background work blocks idle");
    runtime.set_background_source(Some(Arc::new(|| BackgroundWorkSummary {
        active: 0,
        queued: 1,
    })));
    assert!(!runtime.is_idle(), "queued background work blocks idle");
    runtime.set_background_source(None);
    assert!(runtime.is_idle());

    let admitted = runtime.admit_request(
        "ext",
        background.generation,
        RuntimeInputRequest::new(
            "reason",
            InputDelivery::Queue,
            "key-2",
            AgentInput::text("queued"),
        ),
    );
    assert!(admitted.wake);
    assert!(!runtime.is_idle(), "queued extension wake blocks idle");
}

#[test]
fn wait_for_idle_returns_after_another_thread_finishes() {
    let fixture = default_fixture();
    let runtime = fixture.runtime.clone();
    runtime.begin_turn();
    let worker = runtime.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        worker.finish_turn(false);
    });
    assert!(runtime.wait_for_idle(Duration::from_millis(1000)));
    handle.join().unwrap();
    assert!(runtime.is_idle());
}

#[test]
fn abort_cancels_active_turn_and_validates_extension_generation() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let cancel = CancellationToken::new();
    let guard = runtime.begin_turn_guard(cancel.clone());
    assert!(runtime.abort_active_turn());
    assert!(cancel.is_cancelled());
    drop(guard);
    assert!(!runtime.abort_active_turn());
    assert!(runtime.is_idle());

    let error = runtime.abort("ext", Generation::new(999)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    let error = runtime.abort("missing", fixture.generation).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
}

#[test]
fn control_requests_validate_arguments_and_queue_in_order() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let generation = fixture.generation;

    for empty in [
        runtime.compact("ext", generation, Some("")),
        runtime.fork("ext", generation, Some("")),
        runtime.switch_session("ext", generation, ""),
        runtime.navigate_tree("ext", generation, ""),
    ] {
        let error = empty.unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
    }
    assert!(runtime.take_session_control_request().is_none());

    let error = runtime
        .switch_session("ext", Generation::new(7), "session")
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);

    runtime
        .compact("ext", generation, Some("keep decisions"))
        .unwrap();
    runtime.fork("ext", generation, Some("entry-1")).unwrap();
    runtime
        .switch_session("ext", generation, "session-2")
        .unwrap();
    runtime.navigate_tree("ext", generation, "entry-2").unwrap();
    runtime.reload("ext", generation).unwrap();
    runtime.shutdown("ext", generation).unwrap();

    assert!(matches!(
        runtime.take_session_control_request(),
        Some(SessionControlRequest::Compact {
            instructions: Some(ref text),
            ..
        }) if text == "keep decisions"
    ));
    assert!(matches!(
        runtime.take_session_control_request(),
        Some(SessionControlRequest::Fork {
            entry_id: Some(ref id)
        }) if id == "entry-1"
    ));
    assert!(matches!(
        runtime.take_session_control_request(),
        Some(SessionControlRequest::SwitchSession { ref session_id })
            if session_id == "session-2"
    ));
    assert!(matches!(
        runtime.take_session_control_request(),
        Some(SessionControlRequest::NavigateTree { ref entry_id })
            if entry_id == "entry-2"
    ));
    assert!(matches!(
        runtime.take_session_control_request(),
        Some(SessionControlRequest::Reload)
    ));
    assert!(matches!(
        runtime.take_session_control_request(),
        Some(SessionControlRequest::Shutdown)
    ));
    assert!(runtime.take_session_control_request().is_none());
}

#[test]
fn reset_for_session_keeps_queued_control_requests() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    runtime.reload("ext", fixture.generation).unwrap();
    runtime.reset_for_session();
    assert!(matches!(
        runtime.take_session_control_request(),
        Some(SessionControlRequest::Reload)
    ));
}
