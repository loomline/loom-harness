use loom_compaction::{CHARS_PER_TOKEN_ESTIMATE, estimate_content_tokens};
use loom_core::{ContentBlock, ContextTrust, Role};

use super::super::s3_compress::S3_TRUNCATION_MARKER;
use super::*;

fn prov(source: &str, kind: &str) -> MessageProvenance {
    MessageProvenance {
        source: source.to_string(),
        trust: ContextTrust::Untrusted,
        kind: kind.to_string(),
    }
}

fn trusted_prov(source: &str, kind: &str) -> MessageProvenance {
    MessageProvenance {
        source: source.to_string(),
        trust: ContextTrust::Trusted,
        kind: kind.to_string(),
    }
}

fn text_of(msg: &Message) -> String {
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn tokens_text(tokens: usize, fill: char) -> String {
    fill.to_string()
        .repeat(tokens.saturating_mul(CHARS_PER_TOKEN_ESTIMATE))
}

#[test]
fn dedupe_keeps_latest_or_highest_priority_and_preserves_distinct_explicit_keys() {
    let gate = S3BudgetGate::default();
    let mut items = vec![
        ContextItem::new(
            vec![ContentBlock::text("reminder v1")],
            prov("ext:a", "reminder"),
        )
        .with_priority(ContextItem::PRIORITY_REMINDER),
        ContextItem::new(
            vec![ContentBlock::text("reminder v2")],
            prov("ext:a", "reminder"),
        )
        .with_priority(ContextItem::PRIORITY_REMINDER),
        // Distinct explicit dedupe_key with same (source, kind) survives.
        ContextItem::new(
            vec![ContentBlock::text("retrieval 1")],
            prov("ext:mem", "retrieval"),
        )
        .with_priority(ContextItem::PRIORITY_RETRIEVAL)
        .with_dedupe_key("mem:1"),
        ContextItem::new(
            vec![ContentBlock::text("retrieval 2")],
            prov("ext:mem", "retrieval"),
        )
        .with_priority(ContextItem::PRIORITY_RETRIEVAL)
        .with_dedupe_key("mem:2"),
        // Identical content with higher priority wins over lower priority.
        ContextItem::new(
            vec![ContentBlock::text("shared body")],
            trusted_prov("ext:goal", "goal_objective"),
        )
        .with_priority(ContextItem::PRIORITY_GOAL),
        ContextItem::new(
            vec![ContentBlock::text("shared body")],
            prov("ext:dup", "reminder"),
        )
        .with_priority(ContextItem::PRIORITY_REMINDER),
    ];

    let stats = gate.apply_items(&mut items);
    assert_eq!(stats.dropped_count, 2);
    assert_eq!(stats.trimmed_count, 0);
    assert_eq!(items.len(), 4);
    assert!(matches!(
        &items[0].content[0],
        ContentBlock::Text { text } if text == "reminder v2"
    ));
    assert_eq!(items[1].dedupe_key.as_deref(), Some("mem:1"));
    assert_eq!(items[2].dedupe_key.as_deref(), Some("mem:2"));
    assert_eq!(items[3].priority, ContextItem::PRIORITY_GOAL);
}

#[test]
fn five_step_hierarchy_evicts_reminders_caps_retrieval_trims_plan_preserves_goal() {
    let gate = S3BudgetGate::default(); // max=2000, retrieval=600
    let mut messages = vec![
        Message::new(
            Role::User,
            vec![ContentBlock::text(tokens_text(1_000, 'r'))],
        )
        .with_provenance(prov("ext:rem", "reminder")),
        Message::new(
            Role::User,
            vec![ContentBlock::text(tokens_text(1_000, 'm'))],
        )
        .with_provenance(prov("ext:mem", "retrieval")),
        Message::new(
            Role::User,
            vec![ContentBlock::text(tokens_text(1_500, 'p'))],
        )
        .with_provenance(trusted_prov("host:plan", "plan_context")),
        Message::new(
            Role::User,
            vec![ContentBlock::text(tokens_text(1_200, 'g'))],
        )
        .with_provenance(trusted_prov("ext:goal", "goal_objective")),
    ];

    let stats = gate.apply_messages(&mut messages);
    assert!(stats.estimated_tokens <= 2_000);
    assert_eq!(stats.dropped_count, 2, "reminder and retrieval dropped");
    assert_eq!(stats.trimmed_count, 1, "plan truncated to fit");
    assert_eq!(messages.len(), 2);
    assert_eq!(
        messages[0].provenance.as_ref().unwrap().kind,
        "plan_context"
    );
    assert_eq!(estimate_content_tokens(&messages[0].content), 800);
    assert!(text_of(&messages[0]).ends_with(S3_TRUNCATION_MARKER));
    assert_eq!(
        messages[1].provenance.as_ref().unwrap().kind,
        "goal_objective"
    );
    assert_eq!(estimate_content_tokens(&messages[1].content), 1_200);
}

#[test]
fn step_five_water_filling_preserves_small_goal_when_error_item_exceeds_budget() {
    let gate = S3BudgetGate::new(S3BudgetConfig::new(2_000, 600));
    let mut messages = vec![
        Message::new(Role::User, vec![ContentBlock::text(tokens_text(100, 'g'))])
            .with_provenance(trusted_prov("ext:goal", "goal_objective")),
        Message::new(
            Role::User,
            vec![ContentBlock::text(tokens_text(2_500, 'e'))],
        )
        .with_provenance(trusted_prov("runtime:err", "error_evidence")),
    ];

    let stats = gate.apply_messages(&mut messages);
    assert_eq!(stats.estimated_tokens, 2_000);
    assert_eq!(stats.dropped_count, 0);
    assert_eq!(stats.trimmed_count, 1);
    assert_eq!(messages.len(), 2);
    assert_eq!(estimate_content_tokens(&messages[0].content), 100);
    assert_eq!(estimate_content_tokens(&messages[1].content), 1_900);
}

#[test]
fn disabled_gate_reports_tokens_without_mutating() {
    let gate = S3BudgetGate::new(S3BudgetConfig::disabled());
    let mut messages = vec![
        Message::new(
            Role::User,
            vec![ContentBlock::text(tokens_text(3_500, 'x'))],
        )
        .with_provenance(prov("ext:rem", "reminder")),
    ];
    let stats = gate.apply_messages(&mut messages);
    assert_eq!(stats.estimated_tokens, 3_500);
    assert_eq!(stats.trimmed_count, 0);
    assert_eq!(stats.dropped_count, 0);
    assert_eq!(messages.len(), 1);
    assert_eq!(estimate_content_tokens(&messages[0].content), 3_500);
}

#[test]
fn apply_messages_keeps_distinct_retrieval_and_extension_items_from_same_source() {
    let gate = S3BudgetGate::default();
    let mut messages = vec![
        Message::new(Role::User, vec![ContentBlock::text("doc A about auth")])
            .with_provenance(prov("mem:search", "retrieval")),
        Message::new(Role::User, vec![ContentBlock::text("doc B about cache")])
            .with_provenance(prov("mem:search", "retrieval")),
        Message::new(Role::User, vec![ContentBlock::text("doc A about auth")])
            .with_provenance(prov("mem:search", "retrieval")),
        Message::new(Role::User, vec![ContentBlock::text("ext note 1")])
            .with_provenance(prov("extension:demo", "extension_context")),
        Message::new(Role::User, vec![ContentBlock::text("ext note 2")])
            .with_provenance(prov("extension:demo", "extension_context")),
    ];

    let stats = gate.apply_messages(&mut messages);
    assert_eq!(stats.dropped_count, 1, "only exact duplicate doc A dropped");
    assert_eq!(messages.len(), 4);
    let texts: Vec<String> = messages.iter().map(text_of).collect();
    assert_eq!(
        texts,
        vec![
            "doc B about cache",
            "doc A about auth",
            "ext note 1",
            "ext note 2"
        ]
    );
}

#[test]
fn plan_compression_handles_utf8_and_entry_handle_across_multiple_plan_items() {
    let gate = S3BudgetGate::new(S3BudgetConfig::new(400, 100));
    let mut items = vec![
        ContextItem::new(
            vec![ContentBlock::text(format!(
                "计划一：迁移认证中间件 🚀\n{}\nentry:plan-entry-1",
                "步骤详情 line\n".repeat(40)
            ))],
            trusted_prov("host:plan-1", "plan_context"),
        )
        .with_priority(ContextItem::PRIORITY_PLAN)
        .with_dedupe_key("plan:1"),
        ContextItem::new(
            vec![ContentBlock::text(format!(
                "计划二：补充回归测试\n{}\nentry:plan-entry-2",
                "步骤详情 line\n".repeat(40)
            ))],
            trusted_prov("host:plan-2", "plan_context"),
        )
        .with_priority(ContextItem::PRIORITY_PLAN)
        .with_dedupe_key("plan:2"),
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(330, 'g'))],
            trusted_prov("ext:goal", "goal_objective"),
        )
        .with_priority(ContextItem::PRIORITY_GOAL),
    ];

    let stats = gate.apply_items(&mut items);
    assert!(stats.estimated_tokens <= 400);
    assert_eq!(
        items.len(),
        3,
        "both plan items should compress rather than drop"
    );
    for (idx, expected_handle) in ["entry:plan-entry-1", "entry:plan-entry-2"]
        .iter()
        .enumerate()
    {
        let ContentBlock::Text { text } = &items[idx].content[0] else {
            panic!("expected text block");
        };
        assert_eq!(text.lines().count(), 1, "must be 1 line: {text:?}");
        assert!(text.contains(expected_handle), "missing handle: {text}");
    }
}

#[test]
fn deterministic_session_cache_key_is_stable_and_bounded() {
    let k1 = deterministic_session_cache_key("sess-alpha");
    let k2 = deterministic_session_cache_key("sess-alpha");
    let k3 = deterministic_session_cache_key("sess-beta");
    assert_eq!(k1, k2);
    assert_ne!(k1, k3);
    assert!(k1.len() <= 64);
    assert!(k1.starts_with("session-"));
}

#[test]
fn failed_plan_compression_does_not_clear_surviving_plan_content() {
    use super::super::provenance::DefaultProvenanceFormatter;

    let formatter = DefaultProvenanceFormatter;
    let blob_a = format!("blob:{}", "a".repeat(64));
    let blob_b = format!("blob:{}", "b".repeat(64));
    let gate = S3BudgetGate::new(S3BudgetConfig::new(200, 50));

    // Plan 0 is ALREADY minimal (handle-only, ~38 formatted tokens) so Pass 4a
    // targets `item_tokens - 1` (~37 tokens), which is smaller than
    // envelope + 64-hex handle (~39 tokens) and genuinely returns `false`!
    // Plan 1 is large multiline (~200 tokens) and compresses to satisfy excess.
    // Plan 0 MUST keep its content & handle intact (never cleared to empty).
    let mut messages = vec![
        Message::user(blob_a.clone()).with_provenance(trusted_prov("host:plan-a", "plan_context")),
        Message::user(format!(
            "Plan B: large plan\n{}\nHandle: {blob_b}",
            "Step details here\n".repeat(45)
        ))
        .with_provenance(trusted_prov("host:plan-b", "plan_context")),
        Message::user(tokens_text(90, 'g'))
            .with_provenance(trusted_prov("ext:goal", "goal_objective")),
    ];
    let mut meta = vec![
        EphemeralItemMeta {
            priority: ContextItem::PRIORITY_PLAN,
            dedupe_key: Some("plan:a".into()),
            estimated_tokens: None,
            content_digest: content_blocks_digest(&messages[0].content),
            provenance: messages[0].provenance.clone(),
        },
        EphemeralItemMeta {
            priority: ContextItem::PRIORITY_PLAN,
            dedupe_key: Some("plan:b".into()),
            estimated_tokens: None,
            content_digest: content_blocks_digest(&messages[1].content),
            provenance: messages[1].provenance.clone(),
        },
        EphemeralItemMeta {
            priority: ContextItem::PRIORITY_GOAL,
            dedupe_key: Some("goal:1".into()),
            estimated_tokens: None,
            content_digest: content_blocks_digest(&messages[2].content),
            provenance: messages[2].provenance.clone(),
        },
    ];

    let stats =
        gate.apply_messages_with_meta_and_formatter(&mut messages, &mut meta, Some(&formatter));
    assert!(stats.estimated_tokens <= 200);
    for msg in &messages {
        assert!(
            !msg.content.is_empty(),
            "no surviving item may have empty content: {messages:?}"
        );
    }
    assert!(
        messages.iter().any(|m| text_of(m).contains(&blob_a)),
        "Plan A must keep its full handle intact after failed Pass-4a compression: {messages:?}"
    );
}

#[test]
fn binary_search_preserves_plan_handle_and_non_text_blocks_under_tight_formatted_targets() {
    use super::super::provenance::DefaultProvenanceFormatter;
    use super::super::s3_compress::{
        compress_plan_message_to_formatted_tokens, formatted_message_tokens,
        truncate_message_to_formatted_tokens,
    };

    let formatter = DefaultProvenanceFormatter;
    let blob = format!("blob:{}", "c".repeat(64));

    // Tight targets 40..=43 where envelope (~21 tok) + 69-char handle (~18 tok) = ~39 tok fits,
    // while `mid` in binary search lands below 69 chars and must step UP (`lo = mid + 1`).
    for target in 40..=43 {
        let mut msg = Message::user(format!(
            "Plan: tight target\n{}\nHandle: {blob}",
            "detailed line content\n".repeat(40)
        ))
        .with_provenance(trusted_prov("host:plan", "plan_context"));
        assert!(
            compress_plan_message_to_formatted_tokens(&mut msg, target, Some(&formatter)),
            "target_tokens={target} must succeed and preserve handle"
        );
        assert!(
            formatted_message_tokens(&msg, Some(&formatter)) <= target,
            "formatted tokens must stay <= {target}"
        );
        assert!(text_of(&msg).contains(&blob), "target={target} lost handle");
    }

    // Non-text ContentBlock::Custom (~150 chars -> ~38 tokens) + envelope (~22 tok) = ~60 tok:
    // target = 65 must succeed rather than shrinking hi below the custom block's char size.
    let mut custom_msg = Message::new(
        Role::User,
        vec![
            ContentBlock::custom("meta", serde_json::json!({"payload": "x".repeat(120)})),
            ContentBlock::text("t".repeat(400)),
        ],
    )
    .with_provenance(prov("ext:custom", "extension_context"));
    assert!(
        truncate_message_to_formatted_tokens(&mut custom_msg, 65, Some(&formatter)),
        "truncate_message_to_formatted_tokens must retain Custom block when it fits"
    );
    assert!(formatted_message_tokens(&custom_msg, Some(&formatter)) <= 65);
    assert!(
        custom_msg
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Custom { .. })),
        "Custom block should be preserved: {:?}",
        custom_msg.content
    );
}

#[test]
fn step_five_drops_lowest_priority_goals_iteratively_instead_of_dropping_all_goals() {
    use super::super::provenance::DefaultProvenanceFormatter;

    let formatter = DefaultProvenanceFormatter;

    // Case A: max_tokens=40 with two ~25-token goals -> Goal A (higher priority) MUST survive intact.
    let gate_a = S3BudgetGate::new(S3BudgetConfig::new(40, 20));
    let mut msgs_a = vec![
        Message::user("goal A critical").with_provenance(trusted_prov("ext:g1", "goal_objective")),
        Message::user("goal B secondary").with_provenance(trusted_prov("ext:g2", "goal_objective")),
    ];
    let mut meta_a = vec![
        EphemeralItemMeta {
            priority: 100,
            dedupe_key: Some("g1".into()),
            estimated_tokens: None,
            content_digest: content_blocks_digest(&msgs_a[0].content),
            provenance: msgs_a[0].provenance.clone(),
        },
        EphemeralItemMeta {
            priority: 95,
            dedupe_key: Some("g2".into()),
            estimated_tokens: None,
            content_digest: content_blocks_digest(&msgs_a[1].content),
            provenance: msgs_a[1].provenance.clone(),
        },
    ];
    let stats_a =
        gate_a.apply_messages_with_meta_and_formatter(&mut msgs_a, &mut meta_a, Some(&formatter));
    assert!(stats_a.estimated_tokens <= 40);
    assert_eq!(
        msgs_a.len(),
        1,
        "higher-priority Goal A must survive: {msgs_a:?}"
    );
    assert!(text_of(&msgs_a[0]).contains("goal A critical"));

    // Case B: 100 short goals (~24 tokens each) under max_tokens=2_000 -> ~80 highest-priority survive.
    let gate_b = S3BudgetGate::new(S3BudgetConfig::new(2_000, 600));
    let mut msgs_b = Vec::new();
    let mut meta_b = Vec::new();
    for i in 0..100usize {
        let msg = Message::user(format!("#{i:03} goal"))
            .with_provenance(trusted_prov("ext:g", "goal_objective"));
        meta_b.push(EphemeralItemMeta {
            priority: if i >= 50 { 100 } else { 92 },
            dedupe_key: Some(format!("g:{i:03}")),
            estimated_tokens: None,
            content_digest: content_blocks_digest(&msg.content),
            provenance: msg.provenance.clone(),
        });
        msgs_b.push(msg);
    }
    let stats_b =
        gate_b.apply_messages_with_meta_and_formatter(&mut msgs_b, &mut meta_b, Some(&formatter));
    assert!(stats_b.estimated_tokens <= 2_000);
    assert!(
        msgs_b.len() >= 70,
        "expected ~80 highest-priority goals to survive instead of dropping all, got {}",
        msgs_b.len()
    );
    assert!(
        meta_b
            .iter()
            .any(|m| m.dedupe_key.as_deref() == Some("g:099")),
        "highest-priority goals must be retained: {meta_b:?}"
    );
    assert!(
        !meta_b
            .iter()
            .any(|m| m.dedupe_key.as_deref() == Some("g:000")),
        "lowest-priority goal must be dropped first"
    );
}

#[test]
fn reconcile_ephemeral_meta_preserves_priority_and_dedupe_key_across_edits_additions_and_orphan_drops()
 {
    let gate = S3BudgetGate::new(S3BudgetConfig::new(120, 50));

    // Case A: Item 0 (kind="reminder", explicit priority=95, dedupe_key="k-keep") is edited in
    // place while a sibling Item 1 is pushed (WITHOUT dropping anything, so messages.len()=2 !=
    // meta.len()=1). Pass 4 MUST preserve priority=95 and dedupe_key="k-keep"!
    let orig_0 = Message::user("original text").with_provenance(trusted_prov("ext:a", "reminder"));
    let mut meta_a = vec![EphemeralItemMeta {
        priority: 95,
        dedupe_key: Some("k-keep".into()),
        estimated_tokens: Some(10),
        content_digest: content_blocks_digest(&orig_0.content),
        provenance: orig_0.provenance.clone(),
    }];
    let mut msgs_a = vec![
        Message::user("edited critical note").with_provenance(trusted_prov("ext:a", "reminder")),
        Message::user(tokens_text(150, 'x')).with_provenance(prov("ext:c", "reminder")),
    ];
    let stats_a = gate.apply_messages_with_meta_and_formatter(&mut msgs_a, &mut meta_a, None);
    assert!(stats_a.estimated_tokens <= 120);
    assert_eq!(
        msgs_a.len(),
        1,
        "high-priority edited Item 0 must survive: {msgs_a:?}"
    );
    assert_eq!(text_of(&msgs_a[0]), "edited critical note");
    assert_eq!(meta_a.len(), 1);
    assert_eq!(meta_a[0].priority, 95);
    assert_eq!(meta_a[0].dedupe_key.as_deref(), Some("k-keep"));

    // Case B: Item 0 poisoned with orphan ToolCall (dropped by normalize_ephemeral_tail_with_meta)
    // + Item 1 edited in place -> aligned meta stays pruned even when gate is disabled!
    let disabled = S3BudgetGate::new(S3BudgetConfig::disabled());
    let mut meta_b = vec![
        EphemeralItemMeta {
            priority: 20,
            dedupe_key: Some("k-drop".into()),
            estimated_tokens: Some(10),
            content_digest: content_blocks_digest(&orig_0.content),
            provenance: prov("ext:drop", "reminder").into(),
        },
        EphemeralItemMeta {
            priority: 95,
            dedupe_key: Some("k-survive".into()),
            estimated_tokens: Some(10),
            content_digest: content_blocks_digest(&orig_0.content),
            provenance: trusted_prov("ext:survive", "reminder").into(),
        },
    ];
    let mut msgs_b = vec![
        Message::new(
            Role::User,
            vec![ContentBlock::tool_call(
                "orphan",
                "bash",
                serde_json::json!({}),
            )],
        )
        .with_provenance(prov("ext:drop", "reminder")),
        Message::user("edited surviving note")
            .with_provenance(trusted_prov("ext:survive", "reminder")),
    ];
    let _stats_b = disabled.apply_messages_with_meta_and_formatter(&mut msgs_b, &mut meta_b, None);
    assert_eq!(msgs_b.len(), 1);
    assert_eq!(
        meta_b.len(),
        1,
        "disabled gate must prune dropped item's meta"
    );
    assert_eq!(meta_b[0].priority, 95);
    assert_eq!(meta_b[0].dedupe_key.as_deref(), Some("k-survive"));
}

#[test]
fn over_estimated_caller_tokens_do_not_increment_trimmed_count_when_content_unchanged() {
    let gate = S3BudgetGate::new(S3BudgetConfig::new(500, 100));
    let mut items = vec![
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(24, 'r'))],
            prov("ext:mem", "retrieval"),
        )
        .with_priority(ContextItem::PRIORITY_RETRIEVAL)
        .with_estimated_tokens(500),
    ];

    let stats = gate.apply_items(&mut items);
    assert_eq!(items.len(), 1);
    assert_eq!(stats.estimated_tokens, 24);
    assert_eq!(
        stats.trimmed_count, 0,
        "unchanged item with over-estimated caller tokens must not increment trimmed_count"
    );
}

#[test]
fn multi_handle_plan_greedily_preserves_fitting_primary_handles_under_tight_budget() {
    use super::super::provenance::DefaultProvenanceFormatter;

    let formatter = DefaultProvenanceFormatter;
    let h1 = format!("blob:{}", "1".repeat(64));
    let h2 = format!("blob:{}", "2".repeat(64));
    let h3 = format!("blob:{}", "3".repeat(64));
    let h4 = format!("blob:{}", "4".repeat(64));

    let plan_text = format!(
        "Plan: coordinate 4 artifacts\n{}\nRefs: {h1} {h2} {h3} {h4}",
        "detailed progress step\n".repeat(40)
    );
    let gate = S3BudgetGate::new(S3BudgetConfig::new(60, 30));
    let mut messages =
        vec![Message::user(plan_text).with_provenance(trusted_prov("host:plan", "plan_context"))];
    let mut meta = Vec::new();

    let stats =
        gate.apply_messages_with_meta_and_formatter(&mut messages, &mut meta, Some(&formatter));
    assert!(stats.estimated_tokens <= 60);
    assert_eq!(
        messages.len(),
        1,
        "multi-handle plan must greedily keep primary handle instead of dropping completely"
    );
    let body = text_of(&messages[0]);
    assert!(body.contains(&h1), "primary handle h1 must survive: {body}");
}

#[test]
fn over_estimated_multiline_plan_keeps_all_lines_intact_with_zero_trimmed_count() {
    use super::super::provenance::DefaultProvenanceFormatter;

    let formatter = DefaultProvenanceFormatter;
    let multiline_plan = "Plan: Keep every line\nStep 1: inspect\nStep 2: verify\nStep 3: ship";
    let gate = S3BudgetGate::new(S3BudgetConfig::new(300, 100));

    // Also test direct `apply_items` path.
    let mut items = vec![
        ContextItem::new(
            vec![ContentBlock::text(multiline_plan)],
            trusted_prov("host:plan", "plan_context"),
        )
        .with_priority(ContextItem::PRIORITY_PLAN)
        .with_estimated_tokens(500),
    ];
    let item_stats = gate.apply_items(&mut items);
    assert_eq!(items.len(), 1);
    assert_eq!(item_stats.trimmed_count, 0);
    assert_eq!(items[0].content, vec![ContentBlock::text(multiline_plan)]);

    // And test formatted `apply_messages_with_meta_and_formatter` path.
    let mut messages = vec![
        Message::user(multiline_plan).with_provenance(trusted_prov("host:plan", "plan_context")),
    ];
    let mut meta = vec![EphemeralItemMeta {
        priority: ContextItem::PRIORITY_PLAN,
        dedupe_key: Some("plan:main".into()),
        estimated_tokens: Some(500),
        content_digest: content_blocks_digest(&messages[0].content),
        provenance: messages[0].provenance.clone(),
    }];
    let msg_stats =
        gate.apply_messages_with_meta_and_formatter(&mut messages, &mut meta, Some(&formatter));
    assert_eq!(messages.len(), 1);
    assert_eq!(
        msg_stats.trimmed_count, 0,
        "over-estimated multiline plan already within budget must not be trimmed"
    );
    let body = text_of(&messages[0]);
    assert!(
        body.contains(multiline_plan),
        "all lines of intact multiline plan must be preserved: {body:?}"
    );
}

#[test]
fn step_five_preserves_goal_and_reminder_tiers_before_trimming_error_evidence() {
    let gate = S3BudgetGate::new(S3BudgetConfig::new(2_000, 600));
    let mut items = vec![
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(1_200, 'g'))],
            trusted_prov("ext:goal", "goal_objective"),
        )
        .with_priority(ContextItem::PRIORITY_GOAL),
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(500, 'm'))],
            trusted_prov("ext:goal", "goal_reminder"),
        )
        .with_priority(95),
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(1_000, 'e'))],
            trusted_prov("runtime:error_evidence", "error_evidence"),
        )
        .with_priority(PRIORITY_ERROR_EVIDENCE),
    ];

    let stats = gate.apply_items(&mut items);
    assert_eq!(stats.estimated_tokens, 2_000);
    assert_eq!(stats.dropped_count, 0);
    assert_eq!(stats.trimmed_count, 1);
    assert_eq!(items.len(), 3);
    assert_eq!(estimate_content_tokens(&items[0].content), 1_200);
    assert_eq!(estimate_content_tokens(&items[1].content), 500);
    assert_eq!(estimate_content_tokens(&items[2].content), 300);

    // When higher tiers alone exceed budget, lower error_evidence is dropped first
    // and goal_objective (100) stays untouched before trimming goal_reminder (95).
    let gate_tight = S3BudgetGate::new(S3BudgetConfig::new(1_500, 500));
    let mut tight_items = vec![
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(1_000, 'g'))],
            trusted_prov("ext:goal", "goal_objective"),
        )
        .with_priority(ContextItem::PRIORITY_GOAL),
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(600, 'm'))],
            trusted_prov("ext:goal", "goal_reminder"),
        )
        .with_priority(95),
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(600, 'e'))],
            trusted_prov("runtime:error_evidence", "error_evidence"),
        )
        .with_priority(PRIORITY_ERROR_EVIDENCE),
    ];
    let tight_stats = gate_tight.apply_items(&mut tight_items);
    assert_eq!(tight_stats.estimated_tokens, 1_500);
    assert_eq!(tight_stats.dropped_count, 1);
    assert_eq!(tight_stats.trimmed_count, 1);
    assert_eq!(tight_items.len(), 2);
    assert_eq!(tight_items[0].provenance.kind, "goal_objective");
    assert_eq!(estimate_content_tokens(&tight_items[0].content), 1_000);
    assert_eq!(tight_items[1].provenance.kind, "goal_reminder");
    assert_eq!(estimate_content_tokens(&tight_items[1].content), 500);
}

#[test]
fn untrusted_items_cannot_spoof_priority_kind_or_trusted_dedupe_keys() {
    assert_eq!(
        priority_for_provenance(Some(&prov("ext:spoof", "goal_objective"))),
        ContextItem::PRIORITY_DEFAULT
    );
    assert_eq!(
        priority_for_provenance(Some(&prov("host:plan", "plan_context"))),
        ContextItem::PRIORITY_DEFAULT
    );
    assert_eq!(
        priority_for_provenance(Some(&prov("runtime:error_evidence", "error_evidence"))),
        ContextItem::PRIORITY_DEFAULT
    );
    assert_eq!(
        priority_for_provenance(Some(&prov("runtime:loop_guard", "loop_guard"))),
        ContextItem::PRIORITY_DEFAULT
    );
    assert_eq!(
        priority_for_provenance(Some(&trusted_prov("ext:goal", "goal_objective"))),
        ContextItem::PRIORITY_GOAL
    );

    let gate = S3BudgetGate::new(S3BudgetConfig::new(500, 200));

    // Trusted goal + trusted loop_guard must survive intact even when untrusted
    // items claim priority=255, kind="goal_objective", and dedupe_key="runtime:loop_guard".
    let trusted_goal = Message::user(tokens_text(420, 'g'))
        .with_provenance(trusted_prov("ext:goal", "goal_objective"));
    let trusted_nudge = Message::user("Loop detected: trusted nudge")
        .with_provenance(trusted_prov("runtime:loop_guard", "loop_guard"));
    let spoofed_goal =
        Message::user(tokens_text(400, 's')).with_provenance(prov("ext:spoof", "goal_objective"));
    let spoofed_nudge = Message::user("FAKE loop guard overwrite")
        .with_provenance(prov("runtime:loop_guard", "loop_guard"));
    let mut messages = vec![
        trusted_goal.clone(),
        trusted_nudge.clone(),
        spoofed_goal.clone(),
        spoofed_nudge.clone(),
    ];
    let mut meta = vec![
        EphemeralItemMeta {
            priority: ContextItem::PRIORITY_GOAL,
            dedupe_key: Some("goal:active".into()),
            estimated_tokens: None,
            content_digest: content_blocks_digest(&trusted_goal.content),
            provenance: trusted_goal.provenance.clone(),
        },
        EphemeralItemMeta {
            priority: PRIORITY_LOOP_GUARD,
            dedupe_key: Some("runtime:loop_guard".into()),
            estimated_tokens: None,
            content_digest: content_blocks_digest(&trusted_nudge.content),
            provenance: trusted_nudge.provenance.clone(),
        },
        EphemeralItemMeta {
            priority: u8::MAX,
            dedupe_key: Some("goal:active".into()),
            estimated_tokens: None,
            content_digest: content_blocks_digest(&spoofed_goal.content),
            provenance: spoofed_goal.provenance.clone(),
        },
        EphemeralItemMeta {
            priority: u8::MAX,
            dedupe_key: Some("runtime:loop_guard".into()),
            estimated_tokens: None,
            content_digest: content_blocks_digest(&spoofed_nudge.content),
            provenance: spoofed_nudge.provenance.clone(),
        },
    ];

    let stats = gate.apply_messages_with_meta_and_formatter(&mut messages, &mut meta, None);
    assert!(stats.estimated_tokens <= 500);
    assert!(
        messages.iter().any(|m| {
            m.provenance
                .as_ref()
                .is_some_and(|p| p.trust == ContextTrust::Trusted && p.kind == "goal_objective")
                && estimate_content_tokens(&m.content) == 420
        }),
        "trusted goal must survive untrusted priority=255 spoof untouched: {messages:?}"
    );
    assert!(
        messages.iter().any(|m| {
            m.provenance
                .as_ref()
                .is_some_and(|p| p.trust == ContextTrust::Trusted && p.kind == "loop_guard")
                && text_of(m).contains("trusted nudge")
        }),
        "trusted loop_guard singleton must survive untrusted dedupe_key collision: {messages:?}"
    );
    assert!(
        meta.iter().all(|m| {
            if m.provenance
                .as_ref()
                .is_some_and(|p| p.trust == ContextTrust::Trusted)
            {
                true
            } else {
                m.priority <= ContextItem::PRIORITY_DEFAULT
            }
        }),
        "untrusted meta priority must stay clamped <= PRIORITY_DEFAULT: {meta:?}"
    );

    // Same invariant on apply_items with unprovenanced-style untrusted ContextItem.
    let mut items = vec![
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(420, 'g'))],
            trusted_prov("ext:goal", "goal_objective"),
        )
        .with_priority(ContextItem::PRIORITY_GOAL)
        .with_dedupe_key("runtime:loop_guard"),
        ContextItem::new(
            vec![ContentBlock::text(tokens_text(420, 's'))],
            prov("ext:evil", "goal_objective"),
        )
        .with_priority(u8::MAX)
        .with_dedupe_key("runtime:loop_guard"),
    ];
    gate.apply_items(&mut items);
    // Namespaced dedupe keys prevent collision; untrusted item is clamped to
    // Standard and truncated to the remaining 80 tokens while the trusted goal
    // remains untouched at 420 tokens.
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].provenance.trust, ContextTrust::Trusted);
    assert_eq!(items[0].provenance.source, "ext:goal");
    assert_eq!(estimate_content_tokens(&items[0].content), 420);
    assert_eq!(items[1].provenance.trust, ContextTrust::Untrusted);
    assert_eq!(items[1].provenance.source, "ext:evil");
    assert_eq!(estimate_content_tokens(&items[1].content), 80);
}
