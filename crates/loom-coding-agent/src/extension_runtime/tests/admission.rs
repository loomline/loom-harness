use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use futures::StreamExt;
use loom_core::{
    Agent, AgentInput, CancellationToken, ContentBlock, ContextTrust, Message, ModelEvent, Role,
    StopReason,
};
use loom_ext::{
    BackgroundWorkSummary, ExtensionEvent, Generation, InputDelivery, InputOutcome, InputRefusal,
    InputVisibility, RuntimeInputRequest, RuntimeInputSink,
};
use loom_testing::ScriptedProvider;
use serde_json::json;

use super::{default_fixture, fixture, request, session_entry_kinds, user_message};
use crate::config::ExtensionRuntimeSettings;
use crate::extension_runtime::ExtensionRuntime;

fn capture_events(runtime: &ExtensionRuntime) -> Arc<std::sync::Mutex<Vec<ExtensionEvent>>> {
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = events.clone();
    runtime.set_event_emitter(Some(Arc::new(move |event| {
        sink.lock().unwrap().push(event);
    })));
    events
}

fn capture_waker(runtime: &ExtensionRuntime) -> Arc<AtomicUsize> {
    let count = Arc::new(AtomicUsize::new(0));
    let sink = count.clone();
    runtime.set_waker(Some(Arc::new(move || {
        sink.fetch_add(1, Ordering::SeqCst);
    })));
    count
}

fn assistant_tool_call(tool: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call("call-1", tool, json!({}))],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
    })]
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn start_if_idle_delivers_user_input_wake_and_persists_entry() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let waker = capture_waker(runtime);
    let req = request(InputDelivery::StartIfIdle, "key-1", "hello");
    let result = runtime.admit_request("ext", fixture.generation, req);
    assert_eq!(result.outcome, InputOutcome::Started);
    assert_eq!(result.reason, None);
    assert!(result.wake);
    assert_eq!(waker.load(Ordering::SeqCst), 1);

    let entries = session_entry_kinds(&fixture);
    assert_eq!(entries.len(), 1);
    match &entries[0] {
        loom_session::EntryKind::ExtensionInput {
            extension,
            source,
            trigger,
            visibility,
            idempotency_key,
            message,
        } => {
            assert_eq!(extension, "ext");
            assert_eq!(source, "extension:ext");
            assert_eq!(trigger, "reason");
            assert_eq!(*visibility, loom_session::ExtensionInputVisibility::User);
            assert_eq!(idempotency_key, "key-1");
            assert_eq!(
                texts(std::slice::from_ref(message)),
                vec!["hello".to_string()]
            );
            let provenance = message.provenance.as_ref().unwrap();
            assert_eq!(provenance.source, "extension:ext");
            assert_eq!(provenance.trust, ContextTrust::Untrusted);
            assert_eq!(provenance.kind, "extension_input");
        }
        other => panic!("unexpected entry: {other:?}"),
    }

    assert_eq!(runtime.queued_wake_count(), 1);
    let wakes = runtime.take_wake_inputs();
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].input, AgentInput::text("hello"));
    assert!(wakes[0].entry_backed);
    assert!(wakes[0].reserved_slot);
    assert!(!wakes[0].queue_only);
    assert_eq!(runtime.queued_wake_count(), 0);
    assert_eq!(
        runtime.match_wake_trigger(&AgentInput::text("hello")),
        Some("extension:ext".to_string())
    );
    assert_eq!(runtime.match_wake_trigger(&AgentInput::text("hello")), None);
}

#[test]
fn model_only_visibility_enqueues_empty_wake() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let req = request(InputDelivery::StartIfIdle, "model-key", "secret")
        .with_visibility(InputVisibility::ModelOnly);
    let result = runtime.admit_request("ext", fixture.generation, req);
    assert_eq!(result.outcome, InputOutcome::Started);
    assert!(result.wake);
    match &session_entry_kinds(&fixture)[0] {
        loom_session::EntryKind::ExtensionInput {
            visibility,
            message,
            ..
        } => {
            assert_eq!(
                *visibility,
                loom_session::ExtensionInputVisibility::ModelOnly
            );
            assert_eq!(
                texts(std::slice::from_ref(message)),
                vec!["secret".to_string()]
            );
        }
        other => panic!("unexpected entry: {other:?}"),
    }
    let wakes = runtime.take_wake_inputs();
    assert_eq!(wakes.len(), 1);
    assert!(wakes[0].input.is_empty());
    assert!(wakes[0].entry_backed);
    assert_eq!(
        runtime.match_wake_trigger(&AgentInput::default()),
        Some("extension:ext".to_string())
    );
}

#[test]
fn queue_delivery_queues_without_starting_turn_or_counting_turns() {
    let fixture = fixture(ExtensionRuntimeSettings {
        max_consecutive_turns: Some(1),
        ..ExtensionRuntimeSettings::default()
    });
    let runtime = &fixture.runtime;
    let waker = capture_waker(runtime);

    let queued = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::Queue, "q-key", "queued text"),
    );
    assert_eq!(queued.outcome, InputOutcome::Queued);
    assert_eq!(queued.reason, None);
    assert!(queued.wake);
    assert_eq!(waker.load(Ordering::SeqCst), 1);

    let wakes = runtime.take_wake_inputs();
    assert_eq!(wakes.len(), 1);
    assert!(wakes[0].queue_only);
    assert!(wakes[0].entry_backed);
    assert_eq!(wakes[0].input, AgentInput::text("queued text"));
    assert_eq!(
        runtime.match_wake_trigger(&AgentInput::text("queued text")),
        Some("extension:ext".to_string())
    );

    let started = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "s-key", "started text"),
    );
    assert_eq!(
        started.outcome,
        InputOutcome::Started,
        "queueing must not consume the consecutive extension turn budget"
    );
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::StartIfIdle, "s-key-2", "second"),
            )
            .reason,
        Some(InputRefusal::ConfigLimit)
    );

    runtime.begin_turn();
    let while_active = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::Queue, "q-key-2", "while busy"),
    );
    assert_eq!(while_active.outcome, InputOutcome::Queued);
    assert_eq!(runtime.queued_wake_count(), 2);
}

#[tokio::test]
async fn steer_delivery_requires_active_steerable_turn_and_target() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::Steer, "steer-idle", "steer"),
            )
            .reason,
        Some(InputRefusal::NoActiveTurn)
    );

    runtime.begin_turn();
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::Steer, "steer-early", "steer"),
            )
            .reason,
        Some(InputRefusal::TurnNotSteerable)
    );
    runtime.set_steerable(true);
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::Steer, "steer-no-target", "steer"),
            )
            .reason,
        Some(InputRefusal::TurnNotSteerable)
    );
    assert!(session_entry_kinds(&fixture).is_empty());

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("missing_tool"),
        assistant_text("done"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model").build();
    runtime.set_steer_target(agent.clone());
    let waker = capture_waker(runtime);
    let result = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::Steer, "steer-live", "steer now"),
    );
    assert_eq!(result.outcome, InputOutcome::Started);
    assert_eq!(result.reason, None);
    assert!(!result.wake);
    assert_eq!(waker.load(Ordering::SeqCst), 0);
    assert!(runtime.take_wake_inputs().is_empty());
    assert_eq!(session_entry_kinds(&fixture).len(), 1);
    assert!(runtime.consume_steered_message(&user_message("steer now")));
    assert!(!runtime.consume_steered_message(&user_message("steer now")));

    let mut run = agent.run(Vec::new(), "base", CancellationToken::new());
    while run.next().await.is_some() {}
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(texts(&requests[1].messages).contains(&"steer now".to_string()));
}

#[test]
fn refuses_cancelled_when_shutdown_or_stale_generation() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let stale = Generation::new(fixture.generation.get() + 1);
    let result = runtime.admit_request(
        "ext",
        stale,
        request(InputDelivery::StartIfIdle, "stale", "text"),
    );
    assert_eq!(result.outcome, InputOutcome::Refused);
    assert_eq!(result.reason, Some(InputRefusal::Cancelled));
    assert!(!result.wake);

    runtime.set_shutdown();
    let result = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "shutdown", "text"),
    );
    assert_eq!(result.reason, Some(InputRefusal::Cancelled));
    assert!(session_entry_kinds(&fixture).is_empty());
}

#[test]
fn refuses_disabled_for_unknown_or_disabled_extension() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    assert_eq!(
        runtime
            .admit_request(
                "missing",
                fixture.generation,
                request(InputDelivery::StartIfIdle, "k", "text"),
            )
            .reason,
        Some(InputRefusal::Disabled)
    );
    let mut configs = BTreeMap::new();
    configs.insert("ext".to_string(), json!({"enabled": false}));
    runtime.set_configs(configs);
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::StartIfIdle, "k", "text"),
            )
            .reason,
        Some(InputRefusal::Disabled)
    );
    assert!(session_entry_kinds(&fixture).is_empty());
}

#[test]
fn refuses_invalid_input_for_blank_key_or_empty_text() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    for req in [
        request(InputDelivery::StartIfIdle, "   ", "text"),
        RuntimeInputRequest::new(
            "reason",
            InputDelivery::StartIfIdle,
            "empty",
            AgentInput::default(),
        ),
        request(InputDelivery::StartIfIdle, "blank", "   \n\t"),
    ] {
        let result = runtime.admit_request("ext", fixture.generation, req);
        assert_eq!(result.outcome, InputOutcome::Refused);
        assert_eq!(result.reason, Some(InputRefusal::InvalidInput));
    }
    assert!(session_entry_kinds(&fixture).is_empty());
}

#[test]
fn refuses_duplicate_on_active_branch_and_persists_once() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let waker = capture_waker(runtime);
    let first = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "dup", "first"),
    );
    assert_eq!(first.outcome, InputOutcome::Started);
    assert_eq!(waker.load(Ordering::SeqCst), 1);

    let second = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::Queue, "dup", "different text"),
    );
    assert_eq!(second.outcome, InputOutcome::Started);
    assert_eq!(second.reason, Some(InputRefusal::Duplicate));
    assert!(!second.wake);
    assert_eq!(waker.load(Ordering::SeqCst), 1);
    assert_eq!(session_entry_kinds(&fixture).len(), 1);

    // An active-branch persisted input without an in-memory receipt for this
    // runtime still suppresses a duplicate and reports the requested delivery.
    let other = default_fixture();
    other
        .store
        .append(
            &other.session,
            loom_session::EntryKind::ExtensionInput {
                extension: "ext".into(),
                source: "extension:ext".into(),
                trigger: "reason".into(),
                visibility: loom_session::ExtensionInputVisibility::User,
                idempotency_key: "pre".into(),
                message: user_message("pre"),
            },
        )
        .unwrap();
    let duplicate = other.runtime.admit_request(
        "ext",
        other.generation,
        request(InputDelivery::Queue, "pre", "again"),
    );
    assert_eq!(duplicate.outcome, InputOutcome::Queued);
    assert_eq!(duplicate.reason, Some(InputRefusal::Duplicate));
    assert!(!duplicate.wake);
    assert_eq!(session_entry_kinds(&other).len(), 1);
}

#[test]
fn refuses_plan_mode_and_interrupted_until_user_prompt_resets() {
    let fixture = fixture(ExtensionRuntimeSettings {
        max_consecutive_turns: Some(1),
        ..ExtensionRuntimeSettings::default()
    });
    let runtime = &fixture.runtime;
    runtime.set_plan_mode(true);
    let planned = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "plan", "text"),
    );
    assert_eq!(
        planned.reason,
        Some(InputRefusal::Host {
            code: "plan_mode".to_string(),
            message: "plan mode blocks extension input".to_string(),
        })
    );
    runtime.set_plan_mode(false);

    let cancel = CancellationToken::new();
    let guard = runtime.begin_turn_guard(cancel.clone());
    cancel.cancel();
    guard.finish();
    let interrupted = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "int", "text"),
    );
    assert_eq!(interrupted.reason, Some(InputRefusal::Interrupted));

    runtime.note_user_prompt();
    let first = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "one", "text"),
    );
    assert_eq!(first.outcome, InputOutcome::Started);
    let limited = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "two", "text"),
    );
    assert_eq!(limited.reason, Some(InputRefusal::ConfigLimit));

    let mut guard = runtime.begin_turn_guard(CancellationToken::new());
    guard.mark_interrupted();
    guard.finish();
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::StartIfIdle, "marked", "text"),
            )
            .reason,
        Some(InputRefusal::Interrupted)
    );

    runtime.note_user_prompt();
    let reset = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "three", "text"),
    );
    assert_eq!(reset.outcome, InputOutcome::Started);
}

#[test]
fn completed_guard_does_not_interrupt() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let cancel = CancellationToken::new();
    let mut guard = runtime.begin_turn_guard(cancel);
    guard.end_reason(Some(&loom_core::AgentEndReason::Completed));
    guard.finish();
    let result = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "ok", "text"),
    );
    assert_eq!(result.outcome, InputOutcome::Started);
}

#[test]
fn refuses_start_if_idle_for_background_work_and_pending_user_input() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let active = Arc::new(std::sync::Mutex::new(BackgroundWorkSummary {
        active: 1,
        queued: 0,
    }));
    let source_state = active.clone();
    runtime.set_background_source(Some(Arc::new(move || *source_state.lock().unwrap())));
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::StartIfIdle, "bg-active", "text"),
            )
            .reason,
        Some(InputRefusal::BackgroundWork)
    );
    *active.lock().unwrap() = BackgroundWorkSummary {
        active: 0,
        queued: 2,
    };
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::StartIfIdle, "bg-queued", "text"),
            )
            .reason,
        Some(InputRefusal::BackgroundWork)
    );
    let queued = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::Queue, "bg-queue-delivery", "text"),
    );
    assert_eq!(queued.outcome, InputOutcome::Queued);
    runtime.set_background_source(None);
    runtime.take_wake_inputs();

    runtime.mark_local_user_pending(true);
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::StartIfIdle, "local-start", "text"),
            )
            .reason,
        Some(InputRefusal::PendingUserInput)
    );
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::Queue, "local-queue", "text"),
            )
            .reason,
        Some(InputRefusal::PendingUserInput)
    );
    runtime.mark_local_user_pending(false);

    let shared = Arc::new(AtomicBool::new(true));
    runtime.set_shared_user_input_pending_flag(shared.clone());
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::StartIfIdle, "shared-start", "text"),
            )
            .reason,
        Some(InputRefusal::PendingUserInput)
    );
    shared.store(false, Ordering::SeqCst);
    let allowed = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "shared-clear", "text"),
    );
    assert_eq!(allowed.outcome, InputOutcome::Started);

    let pending = Arc::new(std::sync::Mutex::new(vec![AgentInput::text("waiting")]));
    runtime.mark_local_user_pending(true);
    runtime.clear_local_user_pending_if_drained(&pending);
    assert!(runtime.local_user_pending());
    pending.lock().unwrap().clear();
    runtime.clear_local_user_pending_if_drained(&pending);
    assert!(!runtime.local_user_pending());
}

#[test]
fn refuses_busy_config_limit_and_admission_limit() {
    let fixture = fixture(ExtensionRuntimeSettings {
        max_consecutive_turns: Some(1),
        max_pending_inputs: Some(1),
        ..ExtensionRuntimeSettings::default()
    });
    let runtime = &fixture.runtime;
    runtime.begin_turn();
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::StartIfIdle, "busy", "text"),
            )
            .reason,
        Some(InputRefusal::Busy)
    );
    runtime.finish_turn(false);

    let started = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "started", "text"),
    );
    assert_eq!(started.outcome, InputOutcome::Started);
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::StartIfIdle, "second-start", "text"),
            )
            .reason,
        Some(InputRefusal::ConfigLimit)
    );
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::Queue, "queue-full", "text"),
            )
            .reason,
        Some(InputRefusal::AdmissionLimit)
    );
    assert_eq!(session_entry_kinds(&fixture).len(), 1);
}

#[test]
fn admission_limit_applies_to_start_if_idle_queue_and_steer_is_not_queued() {
    let fixture = fixture(ExtensionRuntimeSettings {
        max_pending_inputs: Some(1),
        ..ExtensionRuntimeSettings::default()
    });
    let runtime = &fixture.runtime;
    runtime.begin_turn();
    runtime.finish_turn(false);
    let queued = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::Queue, "one", "text"),
    );
    assert_eq!(queued.outcome, InputOutcome::Queued);
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::StartIfIdle, "two", "text"),
            )
            .reason,
        Some(InputRefusal::AdmissionLimit)
    );
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::Queue, "three", "text"),
            )
            .reason,
        Some(InputRefusal::AdmissionLimit)
    );
}

#[test]
fn flush_admits_pending_requests_and_emits_results() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let events = capture_events(runtime);
    let waker = capture_waker(runtime);
    let first_id = RuntimeInputSink::request_input(
        runtime,
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "flush-1", "hello"),
    )
    .unwrap();
    let second_id = RuntimeInputSink::request_input(
        runtime,
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "", "bad"),
    )
    .unwrap();
    let stale_id = RuntimeInputSink::request_input(
        runtime,
        "ext",
        Generation::new(fixture.generation.get() + 1),
        request(InputDelivery::StartIfIdle, "stale", "hello"),
    )
    .unwrap();
    assert_eq!(first_id, "req-1");
    assert_eq!(second_id, "req-2");
    assert_eq!(stale_id, "req-3");
    assert!(events.lock().unwrap().is_empty());
    assert!(session_entry_kinds(&fixture).is_empty());

    runtime.flush_inner();
    assert_eq!(waker.load(Ordering::SeqCst), 1);
    let events = events.lock().unwrap().clone();
    assert_eq!(events.len(), 3);
    assert_eq!(
        events[0],
        ExtensionEvent::ExtensionInputResult {
            request_id: "req-1".into(),
            outcome: InputOutcome::Started,
            reason: None,
        }
    );
    assert_eq!(
        events[1],
        ExtensionEvent::ExtensionInputResult {
            request_id: "req-2".into(),
            outcome: InputOutcome::Refused,
            reason: Some(InputRefusal::InvalidInput),
        }
    );
    assert_eq!(
        events[2],
        ExtensionEvent::ExtensionInputResult {
            request_id: "req-3".into(),
            outcome: InputOutcome::Refused,
            reason: Some(InputRefusal::Cancelled),
        }
    );
    assert_eq!(session_entry_kinds(&fixture).len(), 1);
    runtime.flush_inner();
    assert_eq!(
        events.len(),
        3,
        "flush drains pending requests exactly once"
    );
}

#[test]
fn admit_request_wakes_but_refusal_does_not() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let waker = capture_waker(runtime);
    runtime.set_plan_mode(true);
    let refused = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "refused", "text"),
    );
    assert_eq!(
        refused.reason,
        Some(InputRefusal::Host {
            code: "plan_mode".to_string(),
            message: "plan mode blocks extension input".to_string(),
        })
    );
    assert_eq!(waker.load(Ordering::SeqCst), 0);
    runtime.set_plan_mode(false);
    runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "admitted", "text"),
    );
    assert_eq!(waker.load(Ordering::SeqCst), 1);
}

#[test]
fn take_wake_inputs_suppresses_matching_steered_message_and_matches_triggers() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "wake-1", "first"),
    );
    let wakes = runtime.take_wake_inputs();
    assert_eq!(wakes.len(), 1);
    assert!(runtime.consume_steered_message(&user_message("first")));
    assert!(!runtime.consume_steered_message(&user_message("first")));
    assert_eq!(runtime.match_wake_trigger(&AgentInput::text("first")), None);
}

#[test]
fn reset_for_session_clears_admission_state() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    runtime.set_plan_mode(false);
    runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "dup", "text"),
    );
    runtime.push_state_update(loom_protocol::ExtensionStateSnapshot {
        extension: "ext".into(),
        key: "k".into(),
        revision: 1,
        value: json!(1),
        status: None,
    });
    runtime.mark_local_user_pending(true);
    runtime.set_shutdown();
    let _ = RuntimeInputSink::request_input(
        runtime,
        "ext",
        fixture.generation,
        request(InputDelivery::Queue, "pending", "text"),
    );
    let fresh = fixture.store.create().unwrap();
    *fixture.session_id.lock().unwrap() = fresh.id.clone();
    runtime.reset_for_session();

    assert!(!runtime.is_shutdown());
    assert!(!runtime.local_user_pending());
    assert!(runtime.take_state_updates().is_empty());
    assert!(runtime.take_wake_inputs().is_empty());
    assert_eq!(runtime.queued_wake_count(), 0);
    let admitted = runtime.admit_request(
        "ext",
        fixture.generation,
        request(InputDelivery::StartIfIdle, "dup", "text"),
    );
    assert_eq!(admitted.outcome, InputOutcome::Started);
    assert_eq!(
        runtime
            .admit_request(
                "ext",
                fixture.generation,
                request(InputDelivery::StartIfIdle, "dup", "text"),
            )
            .reason,
        Some(InputRefusal::Duplicate),
        "fresh receipts allow the same key in the new session"
    );
    runtime.flush_inner();
    assert!(runtime.take_state_updates().is_empty());
}
