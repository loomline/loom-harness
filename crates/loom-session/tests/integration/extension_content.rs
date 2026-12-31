use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{ContentBlock, ContextTrust, ErrorKind, MessageProvenance};
use loom_session::{
    EntryKind, ExtensionContentInput, ExtensionContentVisibility, ExtensionReadEntry,
    FileSessionStore, ParsedLine, Session, SessionEntry, SessionStore, append_extension_content,
    is_client_visible_entry, parse_entry_line, read_extension_entries, session_tree, switch_leaf,
};
use serde_json::json;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-extension-content-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn message_entry(id: &str, parent: Option<&str>, message: loom_core::Message) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::Message { message },
    )
}

fn provenance(source: &str, trust: ContextTrust, kind: &str) -> MessageProvenance {
    MessageProvenance {
        source: source.to_string(),
        trust,
        kind: kind.to_string(),
    }
}

fn content_entry(
    id: &str,
    parent: Option<&str>,
    extension: &str,
    custom_type: &str,
    visibility: ExtensionContentVisibility,
    content: Vec<ContentBlock>,
) -> SessionEntry {
    SessionEntry::new(
        id,
        parent.map(str::to_string),
        EntryKind::ExtensionContent {
            extension: extension.to_string(),
            custom_type: custom_type.to_string(),
            visibility,
            provenance: provenance("extension:acme", ContextTrust::Untrusted, "content"),
            content,
        },
    )
}

fn session(entries: Vec<SessionEntry>, leaf: Option<&str>) -> Session {
    Session::from_entries("s", entries, leaf.map(str::to_string))
}

fn invalid(err: loom_core::LoomError) -> loom_core::LoomError {
    assert_eq!(err.kind, ErrorKind::InvalidRequest, "{}", err.message);
    err
}

#[test]
fn extension_content_wire_format_roundtrip_and_tree_label() {
    let entry = SessionEntry::new(
        "c1",
        Some("u1".to_string()),
        EntryKind::ExtensionContent {
            extension: "acme".to_string(),
            custom_type: "render.card".to_string(),
            visibility: ExtensionContentVisibility::Both,
            provenance: provenance("extension:acme:render", ContextTrust::Trusted, "card"),
            content: vec![
                ContentBlock::text("hello"),
                ContentBlock::custom("acme", json!({"x": 1})),
            ],
        },
    );
    let wire = entry.to_json_line();
    assert_eq!(
        wire,
        r#"{"id":"c1","parentId":"u1","v":2,"type":"extension_content","extension":"acme","custom_type":"render.card","visibility":"both","provenance":{"source":"extension:acme:render","trust":"trusted","kind":"card"},"content":[{"type":"text","text":"hello"},{"type":"custom","kind":"acme","data":{"x":1}}]}"#
    );
    match parse_entry_line(&wire).unwrap() {
        ParsedLine::Entry(parsed) => assert_eq!(parsed, entry),
        other => panic!("expected entry, got {other:?}"),
    }

    for (visibility, wire_name) in [
        (ExtensionContentVisibility::ModelOnly, "model_only"),
        (ExtensionContentVisibility::UserOnly, "user_only"),
        (ExtensionContentVisibility::Both, "both"),
    ] {
        let value = serde_json::to_value(content_entry(
            "e",
            None,
            "acme",
            "note",
            visibility,
            vec![ContentBlock::text("x")],
        ))
        .unwrap();
        assert_eq!(value["visibility"], json!(wire_name));
    }

    let session = session(
        vec![
            message_entry("u1", None, loom_core::Message::user("q")),
            entry,
            message_entry("a1", Some("c1"), loom_core::Message::assistant_text("a")),
        ],
        Some("a1"),
    );
    let tree = session_tree(&session).unwrap();
    let node = tree.nodes.iter().find(|node| node.id == "c1").unwrap();
    assert_eq!(node.kind, "extension_content");
    assert_eq!(node.role, None);
    assert_eq!(
        node.label.as_deref(),
        Some("extension content: acme.render.card")
    );
}

#[test]
fn projection_visibility_matrix_preserves_provenance_and_content() {
    let model_only = content_entry(
        "m",
        Some("u1"),
        "acme",
        "model_note",
        ExtensionContentVisibility::ModelOnly,
        vec![ContentBlock::text("model only")],
    );
    let user_only = content_entry(
        "u",
        Some("m"),
        "acme",
        "user_note",
        ExtensionContentVisibility::UserOnly,
        vec![
            ContentBlock::text("user only"),
            ContentBlock::custom("acme.card", json!({"n": 2})),
        ],
    );
    let both = content_entry(
        "b",
        Some("u"),
        "acme",
        "both_note",
        ExtensionContentVisibility::Both,
        vec![ContentBlock::text("both")],
    );
    let s = session(
        vec![
            message_entry("u1", None, loom_core::Message::user("q")),
            model_only.clone(),
            user_only.clone(),
            both.clone(),
            message_entry("a1", Some("b"), loom_core::Message::assistant_text("a")),
        ],
        Some("a1"),
    );
    let expected_prov = provenance("extension:acme", ContextTrust::Untrusted, "content");
    let model = s.project().unwrap();
    assert_eq!(model.len(), 4);
    assert_eq!(model[0], loom_core::Message::user("q"));
    assert_eq!(model[1].content, vec![ContentBlock::text("model only")]);
    assert_eq!(model[1].provenance.as_ref(), Some(&expected_prov));
    assert_eq!(model[2].content, vec![ContentBlock::text("both")]);
    assert_eq!(model[2].provenance.as_ref(), Some(&expected_prov));
    assert_eq!(model[3], loom_core::Message::assistant_text("a"));

    let client = s.project_client().unwrap();
    assert_eq!(client.len(), 4);
    assert_eq!(client[0], loom_core::Message::user("q"));
    assert_eq!(
        client[1].content,
        vec![
            ContentBlock::text("user only"),
            ContentBlock::custom("acme.card", json!({"n": 2})),
        ]
    );
    assert_eq!(client[1].provenance.as_ref(), Some(&expected_prov));
    assert_eq!(client[2].content, vec![ContentBlock::text("both")]);
    assert_eq!(client[2].provenance.as_ref(), Some(&expected_prov));
    assert_eq!(client[3], loom_core::Message::assistant_text("a"));
    assert_eq!(s.project_client_at("a1").unwrap(), client);

    let client_entries = s.project_client_entries().unwrap();
    let ids: Vec<Option<String>> = client_entries.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(
        ids,
        vec![
            Some("u1".to_string()),
            Some("u".to_string()),
            Some("b".to_string()),
            Some("a1".to_string()),
        ]
    );

    assert!(!is_client_visible_entry(&model_only));
    assert!(is_client_visible_entry(&user_only));
    assert!(is_client_visible_entry(&both));
}

#[test]
fn compaction_boundary_applies_to_extension_content_in_both_projections() {
    let entries = vec![
        message_entry("u1", None, loom_core::Message::user("q")),
        content_entry(
            "c_before",
            Some("u1"),
            "acme",
            "note",
            ExtensionContentVisibility::Both,
            vec![ContentBlock::text("before")],
        ),
        message_entry(
            "a1",
            Some("c_before"),
            loom_core::Message::assistant_text("a1"),
        ),
        SessionEntry::new(
            "comp",
            Some("a1".to_string()),
            EntryKind::Compaction {
                summary: "S".to_string(),
                replaces_up_to: "a1".to_string(),
                tokens_before: None,
                first_kept_entry_id: Some("a1".to_string()),
            },
        ),
        content_entry(
            "c_after",
            Some("comp"),
            "acme",
            "note",
            ExtensionContentVisibility::Both,
            vec![ContentBlock::text("after")],
        ),
        content_entry(
            "c_user_after",
            Some("c_after"),
            "acme",
            "note",
            ExtensionContentVisibility::UserOnly,
            vec![ContentBlock::text("user after")],
        ),
        message_entry("u2", Some("c_user_after"), loom_core::Message::user("q2")),
    ];
    let s = session(entries, Some("u2"));

    let model = s.project().unwrap();
    let model_texts: Vec<String> = model
        .iter()
        .map(|message| match &message.content[0] {
            ContentBlock::Text { text } => text.clone(),
            other => panic!("unexpected block: {other:?}"),
        })
        .collect();
    assert_eq!(
        model_texts,
        vec!["[compaction summary]\nS", "a1", "after", "q2",]
    );

    let client = s.project_client().unwrap();
    let client_texts: Vec<String> = client
        .iter()
        .map(|message| match &message.content[0] {
            ContentBlock::Text { text } => text.clone(),
            other => panic!("unexpected block: {other:?}"),
        })
        .collect();
    assert_eq!(
        client_texts,
        vec!["[compaction summary]\nS", "a1", "after", "user after", "q2",]
    );
}

#[test]
fn append_extension_content_validates_inputs() {
    let dir = TempDir::new();
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = created.id;
    let prov = provenance("extension:acme", ContextTrust::Untrusted, "note");

    let errors = [
        (
            append_extension_content(
                &store,
                &id,
                ExtensionContentInput {
                    extension: "",
                    custom_type: "note",
                    visibility: ExtensionContentVisibility::Both,
                    provenance: prov.clone(),
                    content: vec![ContentBlock::text("x")],
                },
            ),
            "extension id",
        ),
        (
            append_extension_content(
                &store,
                &id,
                ExtensionContentInput {
                    extension: "bad id",
                    custom_type: "note",
                    visibility: ExtensionContentVisibility::Both,
                    provenance: prov.clone(),
                    content: vec![ContentBlock::text("x")],
                },
            ),
            "extension id",
        ),
        (
            append_extension_content(
                &store,
                &id,
                ExtensionContentInput {
                    extension: "acme.x",
                    custom_type: "note",
                    visibility: ExtensionContentVisibility::Both,
                    provenance: prov.clone(),
                    content: vec![ContentBlock::text("x")],
                },
            ),
            "extension id",
        ),
        (
            append_extension_content(
                &store,
                &id,
                ExtensionContentInput {
                    extension: "acme",
                    custom_type: "",
                    visibility: ExtensionContentVisibility::Both,
                    provenance: prov.clone(),
                    content: vec![ContentBlock::text("x")],
                },
            ),
            "custom_type",
        ),
        (
            append_extension_content(
                &store,
                &id,
                ExtensionContentInput {
                    extension: "acme",
                    custom_type: "bad type",
                    visibility: ExtensionContentVisibility::Both,
                    provenance: prov.clone(),
                    content: vec![ContentBlock::text("x")],
                },
            ),
            "custom_type",
        ),
        (
            append_extension_content(
                &store,
                &id,
                ExtensionContentInput {
                    extension: "acme",
                    custom_type: &"t".repeat(65),
                    visibility: ExtensionContentVisibility::Both,
                    provenance: prov.clone(),
                    content: vec![ContentBlock::text("x")],
                },
            ),
            "custom_type",
        ),
        (
            append_extension_content(
                &store,
                &id,
                ExtensionContentInput {
                    extension: "acme",
                    custom_type: "note",
                    visibility: ExtensionContentVisibility::Both,
                    provenance: prov.clone(),
                    content: Vec::new(),
                },
            ),
            "content",
        ),
        (
            append_extension_content(
                &store,
                &id,
                ExtensionContentInput {
                    extension: "acme",
                    custom_type: "note",
                    visibility: ExtensionContentVisibility::Both,
                    provenance: provenance("   ", ContextTrust::Trusted, "note"),
                    content: vec![ContentBlock::text("x")],
                },
            ),
            "source",
        ),
        (
            append_extension_content(
                &store,
                &id,
                ExtensionContentInput {
                    extension: "acme",
                    custom_type: "note",
                    visibility: ExtensionContentVisibility::Both,
                    provenance: provenance("extension:acme", ContextTrust::Trusted, " "),
                    content: vec![ContentBlock::text("x")],
                },
            ),
            "kind",
        ),
    ];
    for (result, needle) in errors {
        let error = invalid(result.unwrap_err());
        assert!(error.message.contains(needle), "{}", error.message);
    }
    let untouched = store.load(&id).unwrap();
    assert!(untouched.entries.is_empty());

    let entry = append_extension_content(
        &store,
        &id,
        ExtensionContentInput {
            extension: "acme_1-b",
            custom_type: "note.card:1",
            visibility: ExtensionContentVisibility::UserOnly,
            provenance: prov.clone(),
            content: vec![ContentBlock::text("x")],
        },
    )
    .unwrap();
    assert!(matches!(
        &entry.kind,
        EntryKind::ExtensionContent {
            extension,
            custom_type,
            visibility: ExtensionContentVisibility::UserOnly,
            provenance: stored,
            content,
        } if extension == "acme_1-b"
            && custom_type == "note.card:1"
            && stored == &prov
            && content == &vec![ContentBlock::text("x")]
    ));
}

#[test]
fn extension_content_is_branch_aware_and_read_entries_include_content() {
    let dir = TempDir::new();
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = created.id;
    let prov = provenance("extension:acme", ContextTrust::Untrusted, "note");

    let u1 = store
        .append(
            &id,
            EntryKind::Message {
                message: loom_core::Message::user("q"),
            },
        )
        .unwrap();
    let main_content = append_extension_content(
        &store,
        &id,
        ExtensionContentInput {
            extension: "acme",
            custom_type: "main",
            visibility: ExtensionContentVisibility::Both,
            provenance: prov.clone(),
            content: vec![ContentBlock::text("main content")],
        },
    )
    .unwrap();
    let a1 = store
        .append(
            &id,
            EntryKind::Message {
                message: loom_core::Message::assistant_text("a1"),
            },
        )
        .unwrap();

    // Fork before main_content: ancestry has no content; new content stays on
    // the forked branch.
    store.fork(&id, &u1.id).unwrap();
    let fork_content = append_extension_content(
        &store,
        &id,
        ExtensionContentInput {
            extension: "acme",
            custom_type: "fork",
            visibility: ExtensionContentVisibility::UserOnly,
            provenance: prov.clone(),
            content: vec![ContentBlock::text("fork content")],
        },
    )
    .unwrap();
    let forked = store.load(&id).unwrap();
    assert_eq!(
        forked.project().unwrap(),
        vec![loom_core::Message::user("q")]
    );
    let client = forked.project_client().unwrap();
    assert_eq!(client.len(), 2);
    assert_eq!(client[1].content, vec![ContentBlock::text("fork content")]);
    assert_eq!(client[1].provenance.as_ref(), Some(&prov));

    assert_eq!(
        read_extension_entries(&forked, "acme", None, None).unwrap(),
        vec![ExtensionReadEntry::Content {
            entry_id: fork_content.id.clone(),
            custom_type: "fork".to_string(),
            visibility: ExtensionContentVisibility::UserOnly,
            provenance: prov.clone(),
            content: vec![ContentBlock::text("fork content")],
        }]
    );
    // Namespace filters only custom entries; content entries remain visible.
    assert_eq!(
        read_extension_entries(&forked, "acme", Some("other"), None).unwrap(),
        vec![ExtensionReadEntry::Content {
            entry_id: fork_content.id.clone(),
            custom_type: "fork".to_string(),
            visibility: ExtensionContentVisibility::UserOnly,
            provenance: prov.clone(),
            content: vec![ContentBlock::text("fork content")],
        }]
    );
    assert_eq!(
        read_extension_entries(&forked, "other", None, None).unwrap(),
        Vec::new()
    );
    assert_eq!(
        read_extension_entries(&forked, "acme", None, Some(&fork_content.id)).unwrap(),
        Vec::new()
    );

    // Switch back to the original branch sees only that branch's content.
    switch_leaf(&store, &id, &a1.id).unwrap();
    let original = store.load(&id).unwrap();
    assert_eq!(
        read_extension_entries(&original, "acme", None, None).unwrap(),
        vec![ExtensionReadEntry::Content {
            entry_id: main_content.id.clone(),
            custom_type: "main".to_string(),
            visibility: ExtensionContentVisibility::Both,
            provenance: prov.clone(),
            content: vec![ContentBlock::text("main content")],
        }]
    );
    assert_eq!(original.project().unwrap().len(), 3);
    assert_eq!(original.project_client().unwrap().len(), 3);
}
