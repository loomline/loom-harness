use serde_json::json;

use loom_core::{
    AgentEndReason, ContentBlock, HookEvent, InteractionKind, InteractionResolution, Message,
    PendingInteraction, PromptDiff, PromptSection, SystemPrompt,
};

fn assert_roundtrip<T>(value: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let json = serde_json::to_value(value).unwrap();
    let back: T = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(&back, value, "roundtrip failed for {json}");
}

#[test]
fn new_content_blocks_roundtrip_and_tags() {
    let hint = ContentBlock::hint("remember the path");
    let custom = ContentBlock::custom("citation", json!({"url": "https://example.com"}));
    for block in [&hint, &custom] {
        assert_roundtrip(block);
    }

    let msg = Message {
        role: loom_core::Role::User,
        content: vec![hint, custom],
        stop_reason: None,
        usage: None,
        provider: None,
        model: None,
        provenance: None,
    };
    assert_roundtrip(&msg);

    let v = serde_json::to_value(ContentBlock::hint("h")).unwrap();
    assert_eq!(v, json!({"type": "hint", "hint": "h"}));
    let v = serde_json::to_value(ContentBlock::custom("k", json!({"a": 1}))).unwrap();
    assert_eq!(v, json!({"type": "custom", "kind": "k", "data": {"a": 1}}));
}

#[test]
fn system_prompt_and_diff_serde_roundtrip() {
    let section = PromptSection::new("base", "Base", "You are helpful.");
    assert_roundtrip(&section);

    let mut prompt = SystemPrompt::new();
    assert!(prompt.is_empty());
    prompt.push(section);
    assert!(!prompt.is_empty());
    assert_eq!(prompt.section("base").unwrap().title, "Base");
    assert!(prompt.section("missing").is_none());
    assert_roundtrip(&prompt);

    let diff = PromptDiff {
        changed_sections: vec!["a".into(), "b".into()],
        changed: true,
    };
    assert_roundtrip(&diff);
}

#[test]
fn prompt_render_formats_sections_and_trims_trailing_whitespace() {
    let empty = SystemPrompt::new();
    assert_eq!(empty.render(), "");

    let mut prompt = SystemPrompt::new();
    prompt.push(PromptSection::new("a", "Title A", "Body A"));
    assert_eq!(prompt.render(), "# Title A\nBody A");

    prompt.push(PromptSection::new("b", "Title B", "Line 1\nLine 2"));
    assert_eq!(
        prompt.render(),
        "# Title A\nBody A\n\n# Title B\nLine 1\nLine 2"
    );
}

#[test]
fn prompt_diff_tracks_added_modified_and_removed_in_order() {
    let mut base = SystemPrompt::new();
    base.push(PromptSection::new("a", "A", "same"));
    base.push(PromptSection::new("b", "B", "old"));
    base.push(PromptSection::new("c", "C", "removed"));

    let mut next = SystemPrompt::new();
    next.push(PromptSection::new("a", "A", "same"));
    next.push(PromptSection::new("b", "B", "new"));
    next.push(PromptSection::new("d", "D", "added"));

    let diff = next.diff(&base);
    assert!(diff.changed);
    assert_eq!(diff.changed_sections, vec!["b", "d", "c"]);

    let same = base.diff(&base);
    assert!(!same.changed);
    assert!(same.changed_sections.is_empty());

    let added_only = next.diff(&next);
    assert!(!added_only.changed);
}

#[test]
fn prompt_diff_detects_order_only_reorder() {
    let mut base = SystemPrompt::new();
    base.push(PromptSection::new("a", "A", "same"));
    base.push(PromptSection::new("b", "B", "same"));

    let mut reordered = SystemPrompt::new();
    reordered.push(PromptSection::new("b", "B", "same"));
    reordered.push(PromptSection::new("a", "A", "same"));

    let diff = reordered.diff(&base);
    assert!(diff.changed, "reordering unchanged sections is a change");
    assert_eq!(diff.changed_sections, vec!["b", "a"]);

    let reverse = base.diff(&reordered);
    assert!(reverse.changed);
    assert_eq!(reverse.changed_sections, vec!["a", "b"]);
}

#[test]
fn prompt_diff_detects_moved_section_at_same_index() {
    let mut base = SystemPrompt::new();
    base.push(PromptSection::new("a", "A", "same"));
    base.push(PromptSection::new("b", "B", "same"));
    base.push(PromptSection::new("x", "X", "same"));
    base.push(PromptSection::new("c", "C", "same"));

    let mut moved = SystemPrompt::new();
    moved.push(PromptSection::new("b", "B", "same"));
    moved.push(PromptSection::new("c", "C", "same"));
    moved.push(PromptSection::new("x", "X", "same"));
    moved.push(PromptSection::new("a", "A", "same"));

    let diff = moved.diff(&base);
    assert!(diff.changed);
    assert_eq!(
        diff.changed_sections,
        vec!["b", "c", "x", "a"],
        "every section participating in an order inversion must be reported"
    );
}

#[test]
fn hook_event_serde_roundtrip_and_tags() {
    let events = vec![
        HookEvent::AgentStart,
        HookEvent::TurnStart { turn: 1 },
        HookEvent::TurnEnd { turn: 1 },
        HookEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
        HookEvent::ModelCallStart {
            model: "test-model".into(),
        },
        HookEvent::ModelCallEnd {
            message: Message::assistant_text("hi"),
        },
        HookEvent::ToolCallStart {
            tool_call_id: "c1".into(),
            tool_name: "read".into(),
            arguments: json!({"path": "a"}),
        },
        HookEvent::ToolCallEnd {
            tool_call_id: "c1".into(),
            tool_name: "read".into(),
            is_error: false,
        },
        HookEvent::SystemPromptAssembled {
            prompt: "# Base\nbody".into(),
        },
        HookEvent::Custom {
            name: "note".into(),
            payload: json!({"x": 1}),
        },
    ];
    for event in &events {
        assert_roundtrip(event);
    }

    assert_eq!(
        serde_json::to_value(&events[0]).unwrap(),
        json!({"type": "agent_start"})
    );
    assert_eq!(
        serde_json::to_value(&events[1]).unwrap(),
        json!({"type": "turn_start", "turn": 1})
    );
    assert_eq!(
        serde_json::to_value(&events[3]).unwrap(),
        json!({"type": "agent_end", "reason": "completed"})
    );
    assert_eq!(
        serde_json::to_value(&events[8]).unwrap(),
        json!({"type": "system_prompt_assembled", "prompt": "# Base\nbody"})
    );
    assert_eq!(
        serde_json::to_value(&events[9]).unwrap(),
        json!({"type": "custom", "name": "note", "payload": {"x": 1}})
    );
}

#[test]
fn pending_interaction_and_resolution_roundtrip_and_optional_fields() {
    let approval =
        PendingInteraction::tool_approval("p1", "call_1", "bash", json!({"cmd": "ls"}), None);
    assert_roundtrip(&approval);
    let v = serde_json::to_value(&approval).unwrap();
    assert_eq!(v["id"], "p1");
    assert_eq!(v["kind"]["type"], "tool_approval");
    assert_eq!(v["kind"]["call_id"], "call_1");
    assert_eq!(v["kind"]["tool_name"], "bash");
    assert_eq!(v["kind"]["arguments"], json!({"cmd": "ls"}));
    assert!(v["kind"].get("reason").is_none());

    let approval_with_reason = PendingInteraction::tool_approval(
        "p2",
        "call_2",
        "edit",
        json!({}),
        Some("mutates files".into()),
    );
    assert_roundtrip(&approval_with_reason);
    let v = serde_json::to_value(&approval_with_reason).unwrap();
    assert_eq!(v["kind"]["reason"], "mutates files");

    let input = PendingInteraction::user_input("p3", "Which file?");
    assert_roundtrip(&input);
    assert_eq!(
        serde_json::to_value(&input).unwrap(),
        json!({"id": "p3", "kind": {"type": "user_input", "prompt": "Which file?"}})
    );
    assert!(matches!(input.kind, InteractionKind::UserInput { .. }));

    let input_with_options =
        PendingInteraction::user_input_with_options("p4", "Which file?", ["a.rs", "b.rs"]);
    assert_roundtrip(&input_with_options);
    assert_eq!(
        serde_json::to_value(&input_with_options).unwrap(),
        json!({
            "id": "p4",
            "kind": {
                "type": "user_input",
                "prompt": "Which file?",
                "options": ["a.rs", "b.rs"]
            }
        })
    );
    // Empty options stay omitted on the wire.
    let empty_options =
        PendingInteraction::user_input_with_options("p5", "Which?", Vec::<&str>::new());
    assert_eq!(
        serde_json::to_value(&empty_options).unwrap(),
        json!({"id": "p5", "kind": {"type": "user_input", "prompt": "Which?"}})
    );

    let approved = InteractionResolution::approved();
    assert_roundtrip(&approved);
    assert_eq!(
        serde_json::to_value(&approved).unwrap(),
        json!({"type": "approved"})
    );

    let approved_always = InteractionResolution::approved_always();
    assert_roundtrip(&approved_always);
    assert_eq!(
        serde_json::to_value(&approved_always).unwrap(),
        json!({"type": "approved_always"})
    );

    let denied = InteractionResolution::denied(None);
    assert_roundtrip(&denied);
    let v = serde_json::to_value(&denied).unwrap();
    assert_eq!(v, json!({"type": "denied"}));

    let denied_reason = InteractionResolution::denied(Some("no".into()));
    assert_roundtrip(&denied_reason);
    assert_eq!(
        serde_json::to_value(&denied_reason).unwrap(),
        json!({"type": "denied", "reason": "no"})
    );

    let answered = InteractionResolution::answered("yes");
    assert_roundtrip(&answered);
    assert_eq!(
        serde_json::to_value(&answered).unwrap(),
        json!({"type": "answered", "answer": "yes"})
    );
}

#[test]
fn usage_prompt_tokens_includes_cache_tokens() {
    let usage = loom_core::Usage {
        input_tokens: 100,
        output_tokens: 20,
        cache_read_input_tokens: Some(30),
        cache_creation_input_tokens: Some(5),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: Some(2.5),
        reasoning_tokens: Some(8),
    };
    assert_eq!(usage.prompt_tokens(), 135);
    assert_roundtrip(&usage);
    let plain = loom_core::Usage {
        input_tokens: 7,
        output_tokens: 1,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    assert_eq!(plain.prompt_tokens(), 7);
    assert_roundtrip(&plain);
    let value = serde_json::to_value(plain).unwrap();
    assert!(
        value.get("budget_units").is_none(),
        "absent units must stay omitted: {value}"
    );
    assert!(
        value.get("reasoning_tokens").is_none(),
        "absent reasoning tokens must stay omitted: {value}"
    );
}
