use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use loom_core::{AgentInput, ContentBlock, ErrorKind, Message, Role};
use loom_ext::{
    CapabilityGrant, EntrySink, ExtensionContext, ExtensionEvent, ExtensionId, ExtensionReadEntry,
    ExtensionStateLevel, ExtensionStateStatus, GenerationClock, HostCapabilities, InputDelivery,
    InputOutcome, MODEL_CALL, RuntimeInputRequest, SESSION_READ, SESSION_WRITE, STATE_WRITE,
    TURN_REQUEST,
};
use serde_json::json;

use super::{TestRuntime, append_custom, default_fixture, manifest, session_entry_kinds};
use crate::extensions::SessionEntrySink;

fn sink(fixture: &TestRuntime) -> SessionEntrySink {
    SessionEntrySink::new(
        fixture.store.clone(),
        fixture.session_id.clone(),
        fixture.runtime.clone(),
    )
}

fn context(fixture: &TestRuntime, id: &str, requires: &[&str]) -> ExtensionContext {
    let clock = Arc::new(GenerationClock::new(fixture.generation));
    let grant =
        CapabilityGrant::from_manifest(&manifest(id, requires), &HostCapabilities::standard())
            .unwrap();
    ExtensionContext::new(ExtensionId::new(id), fixture.generation, grant, clock)
        .with_entry_sink(Arc::new(sink(fixture)))
        .with_input_sink(Arc::new(fixture.runtime.clone()))
        .with_model_job_sink(Arc::new(fixture.runtime.clone()))
}

fn all_capabilities() -> [&'static str; 5] {
    [
        SESSION_WRITE,
        STATE_WRITE,
        SESSION_READ,
        TURN_REQUEST,
        MODEL_CALL,
    ]
}

#[test]
fn append_entry_and_state_use_namespaced_entries_and_queue_state_updates() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let wakes = Arc::new(AtomicUsize::new(0));
    let wake_counter = wakes.clone();
    runtime.set_waker(Some(Arc::new(move || {
        wake_counter.fetch_add(1, Ordering::SeqCst);
    })));
    let ctx = context(&fixture, "ext", &all_capabilities());
    let custom_id = ctx.append_entry("notes", json!({"n": 1})).unwrap();
    assert!(!custom_id.is_empty());
    let state_id = ctx
        .append_state(
            "status",
            json!({"step": 1}),
            Some(ExtensionStateStatus {
                text: "working".into(),
                level: ExtensionStateLevel::Warning,
            }),
        )
        .unwrap();
    assert!(!state_id.is_empty());

    let entries = session_entry_kinds(&fixture);
    assert_eq!(entries.len(), 2);
    match &entries[0] {
        loom_session::EntryKind::Custom { namespace, data } => {
            assert_eq!(namespace.as_deref(), Some("extension:ext:notes"));
            assert_eq!(data, &json!({"n": 1}));
        }
        other => panic!("unexpected entry: {other:?}"),
    }
    match &entries[1] {
        loom_session::EntryKind::ExtensionState {
            extension,
            key,
            value,
            status,
        } => {
            assert_eq!(extension, "ext");
            assert_eq!(key, "status");
            assert_eq!(value, &json!({"step": 1}));
            let status = status.as_ref().unwrap();
            assert_eq!(status.text, "working");
            assert_eq!(status.level, loom_session::ExtensionStateLevel::Warning);
        }
        other => panic!("unexpected entry: {other:?}"),
    }

    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    let updates = runtime.take_state_updates();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].extension, "ext");
    assert_eq!(updates[0].key, "status");
    assert_eq!(updates[0].revision, 2);
    assert_eq!(updates[0].value, json!({"step": 1}));
    let status = updates[0].status.as_ref().unwrap();
    assert_eq!(status.text, "working");
    assert_eq!(status.level, loom_protocol::ExtensionStateLevel::Warning);
    assert!(runtime.take_state_updates().is_empty());

    ctx.append_state(
        "status",
        json!({"step": 2}),
        Some(ExtensionStateStatus {
            text: "done".into(),
            level: ExtensionStateLevel::Success,
        }),
    )
    .unwrap();
    assert_eq!(wakes.load(Ordering::SeqCst), 2);
    let updates = runtime.take_state_updates();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].revision, 3);
    assert_eq!(updates[0].value, json!({"step": 2}));
    assert_eq!(
        updates[0].status.as_ref().unwrap().level,
        loom_protocol::ExtensionStateLevel::Success
    );

    let legacy = sink(&fixture).append_entry("legacy", json!(true)).unwrap();
    assert!(!legacy.is_empty());
    match session_entry_kinds(&fixture).last().unwrap() {
        loom_session::EntryKind::Custom { namespace, data } => {
            assert_eq!(namespace.as_deref(), Some("extension:legacy"));
            assert_eq!(data, &json!(true));
        }
        other => panic!("unexpected entry: {other:?}"),
    }
}

#[test]
fn read_entries_are_owned_and_filtered_with_after_cursor() {
    let fixture = default_fixture();
    let ext_ctx = context(&fixture, "ext", &all_capabilities());
    let other_ctx = context(&fixture, "other", &all_capabilities());
    let first = ext_ctx.append_entry("notes", json!({"n": 1})).unwrap();
    other_ctx
        .append_entry("notes", json!({"owner": "other"}))
        .unwrap();
    ext_ctx.append_entry("notes", json!({"n": 2})).unwrap();
    ext_ctx.append_entry("other-ns", json!({"n": 3})).unwrap();
    ext_ctx.append_state("health", json!("ok"), None).unwrap();
    other_ctx
        .append_state("health", json!("bad"), None)
        .unwrap();
    append_custom(
        fixture.store.as_ref(),
        &fixture.session,
        "subagent",
        json!({"ignored": true}),
    );
    append_custom(
        fixture.store.as_ref(),
        &fixture.session,
        "extension:legacy",
        json!({"ignored": true}),
    );

    let all = ext_ctx.read_entries(None, None).unwrap();
    assert_eq!(all.len(), 4, "{all:?}");
    let declared = |entry: &ExtensionReadEntry| match entry {
        ExtensionReadEntry::Custom {
            namespace, data, ..
        } => Some((namespace.clone(), data.clone())),
        ExtensionReadEntry::State { .. } | ExtensionReadEntry::Content { .. } => None,
    };
    assert_eq!(declared(&all[0]), Some(("notes".into(), json!({"n": 1}))));
    assert_eq!(declared(&all[1]), Some(("notes".into(), json!({"n": 2}))));
    assert_eq!(
        declared(&all[2]),
        Some(("other-ns".into(), json!({"n": 3})))
    );
    match &all[3] {
        ExtensionReadEntry::State {
            key,
            revision,
            value,
            status,
            ..
        } => {
            assert_eq!(key, "health");
            assert_eq!(*revision, 5);
            assert_eq!(value, &json!("ok"));
            assert!(status.is_none());
        }
        other => panic!("unexpected entry: {other:?}"),
    }

    let filtered = ext_ctx.read_entries(Some("notes"), None).unwrap();
    assert_eq!(
        filtered.len(),
        3,
        "state entries ignore the namespace filter"
    );
    assert!(matches!(
        &filtered[0],
        ExtensionReadEntry::Custom { namespace, .. } if namespace == "notes"
    ));
    assert!(matches!(
        &filtered[2],
        ExtensionReadEntry::State { key, .. } if key == "health"
    ));

    let after = ext_ctx.read_entries(Some("notes"), Some(&first)).unwrap();
    assert_eq!(after.len(), 2);
    assert!(matches!(
        &after[0],
        ExtensionReadEntry::Custom { data, .. } if data == &json!({"n": 2})
    ));
    let error = ext_ctx
        .read_entries(None, Some("missing-entry"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("after entry not on active path"));

    let other = other_ctx.read_entries(None, None).unwrap();
    assert_eq!(other.len(), 2, "{other:?}");
    assert!(matches!(
        &other[0],
        ExtensionReadEntry::Custom { namespace, data, .. }
            if namespace == "notes" && data == &json!({"owner": "other"})
    ));
    assert!(matches!(
        &other[1],
        ExtensionReadEntry::State { value, .. } if value == &json!("bad")
    ));

    let legacy = ext_ctx.read_entries(Some("legacy"), None).unwrap();
    assert!(
        legacy
            .iter()
            .all(|entry| !matches!(entry, ExtensionReadEntry::Custom { .. })),
        "legacy namespaces are not extension-owned reads"
    );
}

#[test]
fn session_messages_projects_session_messages_only() {
    let fixture = default_fixture();
    fixture
        .store
        .append(
            &fixture.session,
            loom_session::EntryKind::Message {
                message: Message::new(Role::User, vec![ContentBlock::text("hi")]),
            },
        )
        .unwrap();
    fixture
        .store
        .append(
            &fixture.session,
            loom_session::EntryKind::Message {
                message: Message::assistant_text("hello back"),
            },
        )
        .unwrap();
    append_custom(
        fixture.store.as_ref(),
        &fixture.session,
        "extension:ext:notes",
        json!({"ignored": true}),
    );
    let ctx = context(&fixture, "ext", &all_capabilities());
    let projected = ctx.session_messages().unwrap();
    let expected = fixture
        .store
        .load(&fixture.session)
        .unwrap()
        .project()
        .unwrap();
    assert_eq!(projected, expected);
    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0].role, Role::User);
    assert_eq!(projected[1].role, Role::Assistant);
    assert!(
        projected
            .iter()
            .flat_map(|message| &message.content)
            .all(|block| !matches!(block, ContentBlock::Text { text } if text.contains("ignored")))
    );
}

#[test]
fn capability_checks_fail_closed_before_writing() {
    let fixture = default_fixture();
    let ctx = context(&fixture, "ext", &[]);
    for (error, capability) in [
        (
            ctx.append_entry("notes", json!(1)).unwrap_err(),
            "session:write",
        ),
        (
            ctx.append_state("key", json!(1), None).unwrap_err(),
            "state:write",
        ),
        (ctx.read_entries(None, None).unwrap_err(), "session:read"),
        (ctx.session_messages().unwrap_err(), "session:read"),
        (
            ctx.request_input(RuntimeInputRequest::new(
                "reason",
                InputDelivery::StartIfIdle,
                "k",
                AgentInput::text("text"),
            ))
            .unwrap_err(),
            "turn:request",
        ),
        (
            ctx.model_complete(loom_ext::ModelCompleteRequest {
                purpose: "p".into(),
                system: None,
                messages: vec![Message::user("hi")],
                max_tokens: None,
                idempotency_key: None,
            })
            .unwrap_err(),
            "model:call",
        ),
    ] {
        assert_eq!(error.kind, ErrorKind::Permission, "{capability}: {error:?}");
        assert!(
            error
                .message
                .contains(&format!("missing capability: {capability}")),
            "{capability}: {}",
            error.message
        );
    }
    assert!(session_entry_kinds(&fixture).is_empty());
    assert!(fixture.runtime.take_state_updates().is_empty());

    let full = context(&fixture, "ext", &all_capabilities());
    for (error, needle) in [
        (
            full.append_entry("", json!(1)).unwrap_err(),
            "namespace must not be empty",
        ),
        (
            full.append_state("", json!(1), None).unwrap_err(),
            "state key must not be empty",
        ),
    ] {
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(error.message.contains(needle), "{}", error.message);
    }
    let raw = sink(&fixture);
    let error = raw
        .append_extension_entry("", "notes", json!(1))
        .unwrap_err();
    assert!(error.message.contains("extension id must not be empty"));
    let error = raw.append_extension_entry("ext", "", json!(1)).unwrap_err();
    assert!(error.message.contains("entry namespace must not be empty"));
    let error = raw.append_state("", "key", json!(1), None).unwrap_err();
    assert!(error.message.contains("extension id must not be empty"));
    let error = raw.append_state("ext", "", json!(1), None).unwrap_err();
    assert!(error.message.contains("state key must not be empty"));
}

#[test]
fn context_request_input_stamps_source_and_flushes_results() {
    let fixture = default_fixture();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink_events = events.clone();
    fixture
        .runtime
        .set_event_emitter(Some(Arc::new(move |event| {
            sink_events.lock().unwrap().push(event);
        })));
    let ctx = context(&fixture, "ext", &all_capabilities());
    let mut request = RuntimeInputRequest::new(
        "reason",
        InputDelivery::StartIfIdle,
        "ctx-key",
        AgentInput::text("ctx text"),
    );
    request.source = "spoofed".into();
    let request_id = ctx.request_input(request).unwrap();
    assert_eq!(request_id, "req-1");
    assert!(events.lock().unwrap().is_empty());
    assert!(session_entry_kinds(&fixture).is_empty());
    ctx.flush_runtime_inputs();
    assert_eq!(events.lock().unwrap().len(), 1);
    match &events.lock().unwrap()[0] {
        ExtensionEvent::ExtensionInputResult {
            request_id: id,
            outcome,
            reason,
        } => {
            assert_eq!(id, "req-1");
            assert_eq!(*outcome, InputOutcome::Started);
            assert!(reason.is_none());
        }
        other => panic!("unexpected event: {other:?}"),
    }
    match &session_entry_kinds(&fixture)[0] {
        loom_session::EntryKind::ExtensionInput {
            extension, source, ..
        } => {
            assert_eq!(extension, "ext");
            assert_eq!(source, "extension:ext");
        }
        other => panic!("unexpected entry: {other:?}"),
    }
}

#[test]
fn stale_generation_writes_fail_closed() {
    let fixture = default_fixture();
    let clock = Arc::new(GenerationClock::new(fixture.generation));
    let grant = CapabilityGrant::from_manifest(
        &manifest("ext", &all_capabilities()),
        &HostCapabilities::standard(),
    )
    .unwrap();
    let ctx = ExtensionContext::new(
        ExtensionId::new("ext"),
        fixture.generation,
        grant,
        clock.clone(),
    )
    .with_entry_sink(Arc::new(sink(&fixture)));
    let next = clock.begin_generation();
    assert_ne!(next, fixture.generation);
    for error in [
        ctx.append_entry("notes", json!(1)).unwrap_err(),
        ctx.append_state("key", json!(1), None).unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("stale extension generation"),
            "{}",
            error.message
        );
    }
    assert!(session_entry_kinds(&fixture).is_empty());
    assert!(fixture.runtime.take_state_updates().is_empty());
}

#[test]
fn session_id_switch_targets_new_session() {
    let fixture = default_fixture();
    let sink = sink(&fixture);
    let first = sink
        .append_extension_entry("ext", "notes", json!({"session": "first"}))
        .unwrap();
    assert!(!first.is_empty());
    let fresh = fixture.store.create().unwrap();
    *fixture.session_id.lock().unwrap() = fresh.id.clone();
    sink.append_extension_entry("ext", "notes", json!({"session": "second"}))
        .unwrap();
    assert_eq!(
        fixture.store.load(&fixture.session).unwrap().entries.len(),
        1
    );
    let second = fixture.store.load(&fresh.id).unwrap();
    assert_eq!(second.entries.len(), 1);
    match &second.entries[0].kind {
        loom_session::EntryKind::Custom { namespace, data } => {
            assert_eq!(namespace.as_deref(), Some("extension:ext:notes"));
            assert_eq!(data, &json!({"session": "second"}));
        }
        other => panic!("unexpected entry: {other:?}"),
    }
    let _ = fixture;
}
