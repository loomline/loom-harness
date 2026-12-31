use loom_core::{ContextTrust, LoomError, Message, MessageProvenance};
use loom_session::{
    CURRENT_SCHEMA_VERSION, EntryKind, ExtensionInputVisibility, ExtensionStateLevel,
    ExtensionStateStatus, ParsedLine, Session, SessionEntry, is_client_visible_entry,
    migrate_entry, parse_entry_line, session_tree,
};
use serde_json::json;

fn message_entry(id: &str, parent: Option<&str>, message: Message) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::Message { message },
    )
}

struct InputSpec<'a> {
    extension: &'a str,
    source: &'a str,
    trigger: &'a str,
    visibility: ExtensionInputVisibility,
    idempotency_key: &'a str,
    message: Message,
}

fn input_entry(id: &str, parent: Option<&str>, spec: InputSpec<'_>) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::ExtensionInput {
            extension: spec.extension.to_string(),
            source: spec.source.to_string(),
            trigger: spec.trigger.to_string(),
            visibility: spec.visibility,
            idempotency_key: spec.idempotency_key.to_string(),
            message: spec.message,
        },
    )
}

fn state_entry(
    id: &str,
    parent: Option<&str>,
    extension: &str,
    key: &str,
    value: serde_json::Value,
    status: Option<ExtensionStateStatus>,
) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::ExtensionState {
            extension: extension.to_string(),
            key: key.to_string(),
            value,
            status,
        },
    )
}

fn session(entries: Vec<SessionEntry>, leaf: Option<&str>) -> Session {
    Session::from_entries("s", entries, leaf.map(str::to_string))
}

fn parsed(line: &str) -> SessionEntry {
    match parse_entry_line(line).unwrap() {
        ParsedLine::Entry(entry) => entry,
        other => panic!("expected entry, got {other:?}"),
    }
}

#[test]
fn extension_input_and_state_wire_format_and_roundtrip() {
    let input = input_entry(
        "i1",
        Some("u1"),
        InputSpec {
            extension: "loom-goal",
            source: "extension:loom-goal",
            trigger: "auto_continue",
            visibility: ExtensionInputVisibility::ModelOnly,
            idempotency_key: "key-1",
            message: Message::user("continue"),
        },
    );
    let json = serde_json::to_string(&input).unwrap();
    assert_eq!(
        json,
        r#"{"id":"i1","parentId":"u1","v":2,"type":"extension_input","extension":"loom-goal","source":"extension:loom-goal","trigger":"auto_continue","visibility":"model_only","idempotency_key":"key-1","message":{"role":"user","content":[{"type":"text","text":"continue"}]}}"#
    );
    let round_trip = parsed(&json);
    assert_eq!(round_trip, input);
    assert_eq!(round_trip.schema_version, CURRENT_SCHEMA_VERSION);
    assert_eq!(round_trip.schema_version, 2);
    assert_eq!(migrate_entry(round_trip.clone()).unwrap(), input);

    // Missing visibility defaults to user.
    let default_visibility = parsed(
        r#"{"id":"i2","v":2,"type":"extension_input","extension":"ext","source":"","trigger":"t","idempotency_key":"k","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
    );
    match default_visibility.kind {
        EntryKind::ExtensionInput { visibility, .. } => {
            assert_eq!(visibility, ExtensionInputVisibility::User);
        }
        other => panic!("unexpected kind: {other:?}"),
    }

    let state = state_entry(
        "s1",
        Some("i1"),
        "loom-goal",
        "goal",
        json!({"status": "active"}),
        Some(ExtensionStateStatus {
            text: "active".to_string(),
            level: ExtensionStateLevel::Info,
        }),
    );
    let state_json = serde_json::to_string(&state).unwrap();
    assert_eq!(
        state_json,
        r#"{"id":"s1","parentId":"i1","v":2,"type":"extension_state","extension":"loom-goal","key":"goal","value":{"status":"active"},"status":{"text":"active","level":"info"}}"#
    );
    assert_eq!(parsed(&state_json), state);
    assert_eq!(state.schema_version, 2);

    let plain_state = state_entry("s2", None, "ext", "k", json!(null), None);
    let plain_json = serde_json::to_string(&plain_state).unwrap();
    assert_eq!(
        plain_json,
        r#"{"id":"s2","v":2,"type":"extension_state","extension":"ext","key":"k","value":null}"#
    );
    assert_eq!(parsed(&plain_json), plain_state);

    for (level, wire) in [
        (ExtensionStateLevel::Info, "info"),
        (ExtensionStateLevel::Warning, "warning"),
        (ExtensionStateLevel::Error, "error"),
        (ExtensionStateLevel::Success, "success"),
    ] {
        let entry = state_entry(
            "l",
            None,
            "ext",
            "k",
            json!(1),
            Some(ExtensionStateStatus {
                text: "t".to_string(),
                level,
            }),
        );
        assert_eq!(
            serde_json::to_value(&entry).unwrap()["status"]["level"],
            json!(wire)
        );
    }
}

#[test]
fn legacy_messages_decode_without_provenance_and_serialize_unchanged() {
    let legacy = parsed(
        r#"{"id":"e1","v":2,"type":"message","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}"#,
    );
    match &legacy.kind {
        EntryKind::Message { message } => {
            assert_eq!(message.role, loom_core::Role::User);
            assert_eq!(message.provenance, None);
        }
        other => panic!("unexpected kind: {other:?}"),
    }
    assert_eq!(
        legacy.to_json_line(),
        r#"{"id":"e1","v":2,"type":"message","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}"#
    );

    // Legacy v1 entries without `v` migrate to schema 2 and still decode.
    let migrated = parsed(
        r#"{"id":"e0","type":"message","message":{"role":"user","content":[{"type":"text","text":"old"}]}}"#,
    );
    assert_eq!(migrated.schema_version, 2);
    assert_eq!(
        migrated.kind,
        EntryKind::Message {
            message: Message::user("old")
        }
    );
}

#[test]
fn model_projection_projects_extension_input_and_stamps_provenance() {
    let stamped = input_entry(
        "i1",
        Some("u1"),
        InputSpec {
            extension: "alpha",
            source: "",
            trigger: "auto_continue",
            visibility: ExtensionInputVisibility::ModelOnly,
            idempotency_key: "k1",
            message: Message::user("continue"),
        },
    );
    let sourced = input_entry(
        "i2",
        Some("i1"),
        InputSpec {
            extension: "alpha",
            source: "extension:alpha:custom",
            trigger: "reminder",
            visibility: ExtensionInputVisibility::User,
            idempotency_key: "k2",
            message: Message::user("reminder"),
        },
    );
    let preserved_provenance = MessageProvenance {
        source: "manual".to_string(),
        trust: ContextTrust::Trusted,
        kind: "custom".to_string(),
    };
    let preset = input_entry(
        "i3",
        Some("i2"),
        InputSpec {
            extension: "alpha",
            source: "",
            trigger: "preset",
            visibility: ExtensionInputVisibility::User,
            idempotency_key: "k3",
            message: Message::user("preset").with_provenance(preserved_provenance.clone()),
        },
    );
    let entries = vec![
        message_entry("u1", None, Message::user("q")),
        stamped,
        sourced,
        preset,
        state_entry("s1", Some("i3"), "alpha", "goal", json!(1), None),
        message_entry("a1", Some("s1"), Message::assistant_text("done")),
    ];
    let s = session(entries, Some("a1"));

    let projected = s.project().unwrap();
    assert_eq!(projected.len(), 5);
    assert_eq!(projected[0], Message::user("q"));
    assert_eq!(projected[1].content, Message::user("continue").content);
    assert_eq!(
        projected[1].provenance,
        Some(MessageProvenance {
            source: "extension:alpha".to_string(),
            trust: ContextTrust::Untrusted,
            kind: "extension_input".to_string(),
        })
    );
    assert_eq!(
        projected[2].provenance,
        Some(MessageProvenance {
            source: "extension:alpha:custom".to_string(),
            trust: ContextTrust::Untrusted,
            kind: "extension_input".to_string(),
        })
    );
    assert_eq!(projected[3].provenance, Some(preserved_provenance));
    assert_eq!(projected[4], Message::assistant_text("done"));

    let with_entries = s.project_entries().unwrap();
    let ids: Vec<Option<String>> = with_entries.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(
        ids,
        vec![
            Some("u1".to_string()),
            Some("i1".to_string()),
            Some("i2".to_string()),
            Some("i3".to_string()),
            Some("a1".to_string())
        ]
    );
    assert_eq!(
        s.project_at("a1").unwrap()[1]
            .provenance
            .as_ref()
            .unwrap()
            .source,
        "extension:alpha"
    );
}

#[test]
fn client_projection_filters_only_model_only_extension_input() {
    let visible = input_entry(
        "i_user",
        Some("u1"),
        InputSpec {
            extension: "alpha",
            source: "",
            trigger: "user_visible",
            visibility: ExtensionInputVisibility::User,
            idempotency_key: "k1",
            message: Message::user("visible"),
        },
    );
    let hidden = input_entry(
        "i_model",
        Some("i_user"),
        InputSpec {
            extension: "alpha",
            source: "",
            trigger: "model_only",
            visibility: ExtensionInputVisibility::ModelOnly,
            idempotency_key: "k2",
            message: Message::user("hidden"),
        },
    );
    let state = state_entry("s1", Some("i_model"), "alpha", "goal", json!(1), None);
    let entries = vec![
        message_entry("u1", None, Message::user("q")),
        visible.clone(),
        hidden.clone(),
        state.clone(),
        message_entry("a1", Some("s1"), Message::assistant_text("reply")),
    ];
    let s = session(entries, Some("a1"));

    let model = s.project().unwrap();
    assert_eq!(
        model,
        vec![
            Message::user("q"),
            Message::user("visible").with_provenance(MessageProvenance {
                source: "extension:alpha".to_string(),
                trust: ContextTrust::Untrusted,
                kind: "extension_input".to_string(),
            }),
            Message::user("hidden").with_provenance(MessageProvenance {
                source: "extension:alpha".to_string(),
                trust: ContextTrust::Untrusted,
                kind: "extension_input".to_string(),
            }),
            Message::assistant_text("reply"),
        ]
    );

    let client = s.project_client().unwrap();
    assert_eq!(
        client,
        vec![
            Message::user("q"),
            Message::user("visible").with_provenance(MessageProvenance {
                source: "extension:alpha".to_string(),
                trust: ContextTrust::Untrusted,
                kind: "extension_input".to_string(),
            }),
            Message::assistant_text("reply"),
        ]
    );
    let client_at = s.project_client_at("a1").unwrap();
    assert_eq!(client_at, client);

    let client_entries = s.project_client_entries().unwrap();
    let ids: Vec<Option<String>> = client_entries.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(
        ids,
        vec![
            Some("u1".to_string()),
            Some("i_user".to_string()),
            Some("a1".to_string())
        ]
    );
    assert_eq!(
        client_entries
            .iter()
            .map(|(_, message)| message.clone())
            .collect::<Vec<_>>(),
        client
    );

    assert!(!is_client_visible_entry(&hidden));
    assert!(is_client_visible_entry(&visible));
    assert!(is_client_visible_entry(&state));
    assert!(is_client_visible_entry(&message_entry(
        "m",
        None,
        Message::user("x")
    )));
}

#[test]
fn compaction_boundary_applies_to_model_and_client_projection() {
    let entries = vec![
        message_entry("u1", None, Message::user("q")),
        input_entry(
            "i1",
            Some("u1"),
            InputSpec {
                extension: "alpha",
                source: "",
                trigger: "before_boundary",
                visibility: ExtensionInputVisibility::ModelOnly,
                idempotency_key: "k1",
                message: Message::user("before"),
            },
        ),
        message_entry("a1", Some("i1"), Message::assistant_text("a1")),
        SessionEntry::new(
            "c1",
            Some("a1".to_string()),
            EntryKind::Compaction {
                summary: "S".to_string(),
                replaces_up_to: "a1".to_string(),
                tokens_before: None,
                first_kept_entry_id: Some("a1".to_string()),
            },
        ),
        message_entry("u2", Some("c1"), Message::user("q2")),
        input_entry(
            "i2",
            Some("u2"),
            InputSpec {
                extension: "alpha",
                source: "",
                trigger: "after_boundary",
                visibility: ExtensionInputVisibility::ModelOnly,
                idempotency_key: "k2",
                message: Message::user("after"),
            },
        ),
        message_entry("a2", Some("i2"), Message::assistant_text("a2")),
    ];
    let s = session(entries.clone(), Some("a2"));

    let model = s.project().unwrap();
    assert_eq!(
        model,
        vec![
            Message::user("[compaction summary]\nS"),
            Message::assistant_text("a1"),
            Message::user("q2"),
            Message::user("after").with_provenance(MessageProvenance {
                source: "extension:alpha".to_string(),
                trust: ContextTrust::Untrusted,
                kind: "extension_input".to_string(),
            }),
            Message::assistant_text("a2"),
        ]
    );

    let client = s.project_client().unwrap();
    assert_eq!(
        client,
        vec![
            Message::user("[compaction summary]\nS"),
            Message::assistant_text("a1"),
            Message::user("q2"),
            Message::assistant_text("a2"),
        ]
    );
    let client_at = s.project_client_at("a2").unwrap();
    assert_eq!(client_at, client);
    let client_entries = s.project_client_entries().unwrap();
    let ids: Vec<Option<String>> = client_entries.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(
        ids,
        vec![
            None,
            Some("a1".to_string()),
            Some("u2".to_string()),
            Some("a2".to_string())
        ]
    );

    // A model-only entry can itself be the inclusive compaction boundary; the
    // boundary lookup uses the full path and client projection filters it out.
    let mut boundary_entries = entries;
    if let EntryKind::Compaction {
        first_kept_entry_id,
        ..
    } = &mut boundary_entries[3].kind
    {
        *first_kept_entry_id = Some("i1".to_string());
    }
    let boundary_session = session(boundary_entries, Some("a2"));
    let model_boundary = boundary_session.project().unwrap();
    assert_eq!(model_boundary[0], Message::user("[compaction summary]\nS"));
    assert_eq!(model_boundary[1].content, Message::user("before").content);
    assert_eq!(
        model_boundary[1].provenance.as_ref().unwrap().source,
        "extension:alpha"
    );
    let client_boundary = boundary_session.project_client().unwrap();
    assert_eq!(
        client_boundary,
        vec![
            Message::user("[compaction summary]\nS"),
            Message::assistant_text("a1"),
            Message::user("q2"),
            Message::assistant_text("a2"),
        ]
    );
}

#[test]
fn tree_kind_names_and_labels_for_extension_entries() {
    let long_trigger = "t".repeat(200);
    let entries = vec![
        message_entry("u1", None, Message::user("q")),
        input_entry(
            "i1",
            Some("u1"),
            InputSpec {
                extension: "loom-goal",
                source: "",
                trigger: "auto_continue",
                visibility: ExtensionInputVisibility::ModelOnly,
                idempotency_key: "k1",
                message: Message::user("continue"),
            },
        ),
        state_entry(
            "s1",
            Some("i1"),
            "loom-goal",
            "goal",
            json!({"status": "active"}),
            Some(ExtensionStateStatus {
                text: "active".to_string(),
                level: ExtensionStateLevel::Info,
            }),
        ),
        state_entry(
            "s2",
            Some("s1"),
            "loom-goal",
            "budget",
            json!({}),
            Some(ExtensionStateStatus {
                text: "low  budget".to_string(),
                level: ExtensionStateLevel::Warning,
            }),
        ),
        state_entry("s3", Some("s2"), "loom-goal", "plain", json!(null), None),
        input_entry(
            "i2",
            Some("s3"),
            InputSpec {
                extension: "loom-goal",
                source: "",
                trigger: &long_trigger,
                visibility: ExtensionInputVisibility::User,
                idempotency_key: "k2",
                message: Message::user("long"),
            },
        ),
    ];
    let s = session(entries, Some("i2"));
    let tree = session_tree(&s).unwrap();
    assert_eq!(tree.nodes.len(), 6);

    let input = &tree.nodes[1];
    assert_eq!(input.kind, "extension_input");
    assert_eq!(input.role, None);
    assert_eq!(
        input.label.as_deref(),
        Some("extension input: auto_continue")
    );
    assert!(input.on_path);

    let state = &tree.nodes[2];
    assert_eq!(state.kind, "extension_state");
    assert_eq!(
        state.label.as_deref(),
        Some("state: loom-goal.goal (info: active)")
    );

    let warning = &tree.nodes[3];
    assert_eq!(
        warning.label.as_deref(),
        Some("state: loom-goal.budget (warning: low budget)")
    );

    let plain = &tree.nodes[4];
    assert_eq!(plain.label.as_deref(), Some("state: loom-goal.plain"));

    let long = &tree.nodes[5];
    let label = long.label.as_deref().unwrap();
    assert!(label.starts_with("extension input: "));
    assert!(label.ends_with("..."));
    assert_eq!(label.chars().count(), 123);
}

#[test]
fn projection_helpers_return_errors_for_unknown_leaf() {
    let s = session(
        vec![message_entry("u1", None, Message::user("q"))],
        Some("u1"),
    );
    let err: LoomError = s.project_client_at("missing").unwrap_err();
    assert_eq!(err.kind, loom_core::ErrorKind::Session);
}
