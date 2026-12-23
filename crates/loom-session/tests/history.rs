use loom_compaction::CHARS_PER_TOKEN_ESTIMATE;
use loom_core::{ContentBlock, ContextTrust, ErrorKind, Message, MessageProvenance, Role};
use loom_session::{
    DEFAULT_HISTORY_SEARCH_MAX_TOKENS, EntryKind, HistorySearchOptions, Session, SessionEntry,
    read_session_entry_page, search_session_history,
};

fn build_compacted_session() -> Session {
    let prov = MessageProvenance {
        source: "external:notes".to_string(),
        trust: ContextTrust::Untrusted,
        kind: "context".to_string(),
    };
    let e1 = SessionEntry::new(
        "e1",
        None,
        EntryKind::Message {
            message: Message::user(
                "Earlier discussion about QuantumWidget deployment token alpha-99",
            )
            .with_provenance(prov),
        },
    );
    let e2 = SessionEntry::new(
        "e2",
        Some("e1".to_string()),
        EntryKind::Message {
            message: Message::assistant(vec![ContentBlock::tool_call(
                "call-1",
                "fetch_config",
                serde_json::json!({"env": "prod"}),
            )]),
        },
    );
    let e3 = SessionEntry::new(
        "e3",
        Some("e2".to_string()),
        EntryKind::Message {
            message: Message::tool_results(vec![ContentBlock::tool_result(
                "call-1",
                Some("fetch_config".to_string()),
                vec![ContentBlock::text(
                    "QuantumWidget config loaded: αβγδεζηθ endpoint=https://prod.invalid/v2",
                )],
                false,
            )]),
        },
    );
    let e4 = SessionEntry::new(
        "e4",
        Some("e3".to_string()),
        EntryKind::Message {
            message: Message::user("Let us continue with the post-compaction task."),
        },
    );
    let e5 = SessionEntry::new(
        "e5",
        Some("e4".to_string()),
        EntryKind::Compaction {
            summary: "Compacted earlier QuantumWidget setup.".to_string(),
            replaces_up_to: "e3".to_string(),
            tokens_before: Some(12_000),
            first_kept_entry_id: Some("e4".to_string()),
        },
    );
    let e6 = SessionEntry::new(
        "e6",
        Some("e5".to_string()),
        EntryKind::Message {
            message: Message::assistant_text("Continuing after compaction."),
        },
    );
    // An abandoned sibling branch that must never leak into current_path search/read.
    let abandoned = SessionEntry::new(
        "e-abandoned",
        Some("e1".to_string()),
        EntryKind::Message {
            message: Message::user("QuantumWidget secret on abandoned branch"),
        },
    );

    Session {
        id: "sess-1".to_string(),
        entries: vec![e1, e2, e3, e4, e5, e6, abandoned],
        leaf: Some("e6".to_string()),
    }
}

#[test]
fn search_session_history_recovers_pre_compaction_entries_and_filters_by_role_and_range() {
    let session = build_compacted_session();

    // Verify normal projection no longer contains e1/e2/e3 (they are pre-compaction).
    let projected = session.project().unwrap();
    assert!(!projected.iter().any(|msg| {
        msg.content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if text.contains("alpha-99")))
    }));

    // Full-path history search finds pre-compaction entries and ignores abandoned branches.
    let hits =
        search_session_history(&session, &HistorySearchOptions::new("quantum_widget")).unwrap();
    let ids: Vec<&str> = hits.iter().map(|h| h.entry_id.as_str()).collect();
    assert!(
        ids.contains(&"e1"),
        "must find pre-compaction user entry: {ids:?}"
    );
    assert!(
        ids.contains(&"e3"),
        "must find pre-compaction tool result: {ids:?}"
    );
    assert!(ids.contains(&"e5"), "must find compaction summary: {ids:?}");
    assert!(
        !ids.contains(&"e-abandoned"),
        "abandoned branch must not appear: {ids:?}"
    );

    let e1_hit = hits.iter().find(|h| h.entry_id == "e1").unwrap();
    assert_eq!(e1_hit.handle, "entry:e1");
    assert_eq!(e1_hit.role, Some(Role::User));
    assert_eq!(e1_hit.kind, "message");
    assert_eq!(
        e1_hit.provenance.as_ref().map(|p| p.source.as_str()),
        Some("external:notes")
    );

    // Role filter narrows strictly to Role::Tool.
    let tool_hits = search_session_history(
        &session,
        &HistorySearchOptions {
            query: "QuantumWidget".to_string(),
            role_filter: Some(Role::Tool),
            ..HistorySearchOptions::default()
        },
    )
    .unwrap();
    assert_eq!(tool_hits.len(), 1);
    assert_eq!(tool_hits[0].entry_id, "e3");
    assert_eq!(tool_hits[0].handle, "entry:e3");

    // Range filter (after e1, before e5) isolates e3 only.
    let ranged = search_session_history(
        &session,
        &HistorySearchOptions {
            query: "QuantumWidget".to_string(),
            after_entry_id: Some("e1".to_string()),
            before_entry_id: Some("e5".to_string()),
            ..HistorySearchOptions::default()
        },
    )
    .unwrap();
    assert_eq!(ranged.len(), 1);
    assert_eq!(ranged[0].entry_id, "e3");
}

#[test]
fn search_session_history_enforces_strict_max_tokens_budget() {
    assert_eq!(DEFAULT_HISTORY_SEARCH_MAX_TOKENS, 1_500);

    let mut entries = Vec::new();
    let mut parent = None;
    for i in 0..40 {
        let id = format!("e-{i}");
        let body = format!("needle_token match number {i} {}", "word ".repeat(80));
        entries.push(SessionEntry::new(
            id.clone(),
            parent,
            EntryKind::Message {
                message: Message::user(body),
            },
        ));
        parent = Some(id);
    }
    let session = Session {
        id: "sess-budget".to_string(),
        entries,
        leaf: parent,
    };

    let budget_tokens = 120;
    let hits = search_session_history(
        &session,
        &HistorySearchOptions {
            query: "needle_token".to_string(),
            max_results: 40,
            max_tokens: budget_tokens,
            ..HistorySearchOptions::default()
        },
    )
    .unwrap();
    assert!(!hits.is_empty());
    assert!(hits.len() < 40, "token cap must trim hit list");

    let total_tokens: usize = hits
        .iter()
        .map(|h| {
            let chars = h.entry_id.chars().count()
                + h.handle.chars().count()
                + h.kind.chars().count()
                + h.snippet.chars().count();
            chars.div_ceil(CHARS_PER_TOKEN_ESTIMATE)
        })
        .sum();
    assert!(
        total_tokens <= budget_tokens,
        "estimated hit tokens ({total_tokens}) exceeded budget ({budget_tokens})"
    );
}

#[test]
fn read_session_entry_page_paginates_pre_compaction_entry_on_utf8_boundaries() {
    let session = build_compacted_session();

    let mut offset = 0usize;
    let mut reassembled = String::new();
    let mut page_count = 0usize;
    loop {
        let page = read_session_entry_page(&session, "e3", offset, 15).unwrap();
        assert_eq!(page.handle, "entry:e3");
        assert_eq!(page.entry_id, "e3");
        assert_eq!(page.role, Some(Role::Tool));
        reassembled.push_str(&page.content);
        page_count += 1;
        if let Some(next) = page.next_offset {
            assert!(page.has_more);
            assert!(next > offset);
            offset = next;
        } else {
            assert!(!page.has_more);
            assert_eq!(reassembled.len(), page.total_bytes);
            break;
        }
    }
    assert!(page_count > 3);
    assert!(reassembled.contains("fetch_config"));
    assert!(reassembled.contains("αβγδεζηθ"));
    assert!(reassembled.contains("https://prod.invalid/v2"));

    // Reading an entry on an abandoned branch fails closed with NotFound.
    let err = read_session_entry_page(&session, "e-abandoned", 0, 100).unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);
}
