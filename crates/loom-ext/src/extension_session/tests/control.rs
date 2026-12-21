//! Unit tests for idle detection, abort, and session control queuing.

use std::sync::Arc;
use std::time::Duration;

use crate::{
    BackgroundWorkSummary, Generation, InputDelivery, RuntimeInputRequest, RuntimeInputSink,
    SessionControlSink,
};
use loom_core::{AgentInput, CancellationToken, ErrorKind};

use crate::extension_session::SessionControlRequest;

use super::{default_fixture, published_snapshot_at_generation};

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
            extension: ref ext,
            generation: issued,
            instructions: Some(ref text),
        }) if ext == "ext" && issued == generation && text == "keep decisions"
    ));
    assert!(matches!(
        runtime.take_session_control_request(),
        Some(SessionControlRequest::Fork {
            extension: ref ext,
            generation: issued,
            entry_id: Some(ref id),
        }) if ext == "ext" && issued == generation && id == "entry-1"
    ));
    assert!(matches!(
        runtime.take_session_control_request(),
        Some(SessionControlRequest::SwitchSession {
            extension: ref ext,
            generation: issued,
            ref session_id,
        }) if ext == "ext" && issued == generation && session_id == "session-2"
    ));
    assert!(matches!(
        runtime.take_session_control_request(),
        Some(SessionControlRequest::NavigateTree {
            extension: ref ext,
            generation: issued,
            ref entry_id,
        }) if ext == "ext" && issued == generation && entry_id == "entry-2"
    ));
    assert!(matches!(
        runtime.take_session_control_request(),
        Some(SessionControlRequest::Reload {
            extension: ref ext,
            generation: issued,
        }) if ext == "ext" && issued == generation
    ));
    assert!(matches!(
        runtime.take_session_control_request(),
        Some(SessionControlRequest::Shutdown {
            extension: ref ext,
            generation: issued,
        }) if ext == "ext" && issued == generation
    ));
    assert!(runtime.take_session_control_request().is_none());
}

#[test]
fn reset_for_session_clears_queued_control_requests() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    runtime.reload("ext", fixture.generation).unwrap();
    runtime.reset_for_session();
    assert!(runtime.take_session_control_request().is_none());
}

#[test]
fn applyable_control_drops_stale_generation_and_missing_or_disabled_extensions() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let first_generation = fixture.generation;
    runtime.reload("ext", first_generation).unwrap();
    runtime
        .fork("ext", first_generation, Some("entry-1"))
        .unwrap();

    let next = published_snapshot_at_generation(2, &[("ext", &[])]);
    let second_generation = next.generation();
    assert_ne!(second_generation, first_generation);
    runtime.set_snapshot(Some(next));

    // The control issued by generation 1 must drop before any current control.
    runtime.shutdown("ext", second_generation).unwrap();
    match runtime.take_applyable_session_control_request() {
        Some(SessionControlRequest::Shutdown {
            extension,
            generation,
        }) => {
            assert_eq!(extension, "ext");
            assert_eq!(generation, second_generation);
        }
        other => panic!("expected current shutdown control, got {other:?}"),
    }
    assert!(runtime.take_applyable_session_control_request().is_none());

    runtime.reload("ext", second_generation).unwrap();
    let mut configs = std::collections::BTreeMap::new();
    configs.insert("ext".to_string(), serde_json::json!({"enabled": false}));
    runtime.set_configs(configs);
    assert!(runtime.take_applyable_session_control_request().is_none());

    runtime.set_configs(Default::default());
    let next = published_snapshot_at_generation(3, &[("other", &[])]);
    runtime.set_snapshot(Some(next));
    runtime.reload("ext", second_generation).unwrap_err();
    // A queued value from an extension missing in the current snapshot drops.
    runtime.emit_session_control(SessionControlRequest::Reload {
        extension: "ext".to_string(),
        generation: Generation::new(3),
    });
    assert!(runtime.take_applyable_session_control_request().is_none());
}
