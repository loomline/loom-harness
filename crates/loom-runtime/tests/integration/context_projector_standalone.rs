//! Standalone `RuntimeRequestProjector` regression tests covering:
//! - Microcompact trigger gating at epoch start (no unconditional compaction)
//! - Reused `tool_call_id` frozen override isolation across batches
//! - `max_images` 1 -> 0 -> 1 image restoration epoch bump
//! - Tool tail-append combined with S2 message prefix divergence
//! - Standalone `ResultCompactability` derivation and fail-closed default

use std::sync::{Arc, Mutex};

use loom_core::{
    ContentBlock, ExecutionMode, MediaKind, MediaSource, Message, ModelParams, ProjectionInput,
    PromptSection, RequestProjector, ResultCompactability, Role, SystemPrompt, ToolAnnotations,
    ToolDefinition, ToolExposure, ToolSpec,
};
use loom_runtime::{EpochSwitchReason, RuntimeRequestProjector};
use loom_session::{EntryKind, MicroCompactionConfig, SessionStore};
use loom_testing::MemorySessionStore;
use serde_json::json;

fn tool_result_text(msg: &Message) -> String {
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
            ),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn make_tool_batch(call_id: &str, tool_name: &str, result_text: &str) -> [Message; 2] {
    [
        Message::assistant(vec![ContentBlock::tool_call(call_id, tool_name, json!({}))]),
        Message::tool_results(vec![ContentBlock::tool_result(
            call_id,
            Some(tool_name.to_string()),
            vec![ContentBlock::text(result_text)],
            false,
        )]),
    ]
}

fn tool_spec(name: &str, read_only_hint: bool, compactability: ResultCompactability) -> ToolSpec {
    ToolSpec {
        name: name.to_string(),
        description: format!("{name} tool"),
        parameters: json!({"type": "object"}),
        timeout: None,
        execution_mode: ExecutionMode::Parallel,
        exposure: ToolExposure::Direct,
        namespace: None,
        default_active: true,
        annotations: ToolAnnotations {
            read_only_hint,
            ..ToolAnnotations::default()
        },
        result_compactability: compactability,
    }
}

fn image_message(label: &str) -> Message {
    Message::new(
        Role::User,
        vec![
            ContentBlock::text(label),
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                source: MediaSource::Base64 {
                    data: "aGVsbG8=".to_string(),
                },
                name: Some(format!("{label}.png")),
            },
        ],
    )
}

#[test]
fn epoch_start_with_disabled_ttl_and_unmet_soft_limit_performs_zero_microcompaction() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let mut messages = vec![Message::user("start")];
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: messages[0].clone(),
            },
        )
        .unwrap();

    for i in 0..4 {
        let body = format!("BATCH_{i}_{}_END_{i}", "A".repeat(4_000));
        for msg in make_tool_batch(&format!("call-{i}"), "reader", &body) {
            store
                .append(
                    &session_id,
                    EntryKind::Message {
                        message: msg.clone(),
                    },
                )
                .unwrap();
            messages.push(msg);
        }
    }

    // Both idle TTL and soft_limit are disabled (`None`).
    let projector = RuntimeRequestProjector::new(
        Arc::clone(&store),
        Arc::new(Mutex::new(session_id.clone())),
        5,
    )
    .with_idle_cache_ttl(None)
    .with_soft_limit_tokens(None)
    .with_microcompact_config(MicroCompactionConfig {
        keep_batches: 1,
        max_tool_result_chars: 200,
        min_savings_tokens: 1,
        ..MicroCompactionConfig::default()
    });
    let specs = [tool_spec("reader", true, ResultCompactability::Default)];
    let prompt_v1 = SystemPrompt {
        sections: vec![PromptSection::new("role", "Role", "v1")],
    };
    let params = ModelParams::default();

    // Epoch 1 (Initial): MUST perform zero microcompaction.
    let p1 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt_v1,
                tools: &[],
                tool_specs: &specs,
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let r1 = projector.last_report().unwrap();
    assert_eq!(r1.context_epoch, 1);
    assert_eq!(r1.epoch_switch_reason, Some(EpochSwitchReason::Initial));
    assert_eq!(r1.microcompacted_count, 0);
    assert_eq!(p1, messages);

    // Epoch 2 (SystemPromptChanged) with unmet soft_limit (1_000_000) and TTL disabled:
    // MUST still perform zero microcompaction!
    projector.set_soft_limit_tokens(Some(1_000_000));
    let prompt_v2 = SystemPrompt {
        sections: vec![PromptSection::new("role", "Role", "v2")],
    };
    let p2 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt_v2,
                tools: &[],
                tool_specs: &specs,
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let r2 = projector.last_report().unwrap();
    assert_eq!(r2.context_epoch, 2);
    assert_eq!(
        r2.epoch_switch_reason,
        Some(EpochSwitchReason::SystemPromptChanged)
    );
    assert_eq!(r2.microcompacted_count, 0);
    assert_eq!(p2, messages);
}

#[test]
fn reused_tool_call_id_across_distinct_batches_does_not_clobber_override_or_handle() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let mut messages = vec![Message::user("start")];
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: messages[0].clone(),
            },
        )
        .unwrap();

    // Two distinct batches reusing the EXACT same `tool_call_id` ("dup-call")!
    let body_first = format!("FIRST_HEAD_{}_FIRST_TAIL", "1".repeat(4_000));
    let body_second = format!("SECOND_HEAD_{}_SECOND_TAIL", "2".repeat(4_000));

    let mut first_entry_id = String::new();
    let mut second_entry_id = String::new();

    for (batch_idx, body) in [(&body_first), (&body_second)].into_iter().enumerate() {
        for (msg_offset, msg) in make_tool_batch("dup-call", "reader", body)
            .into_iter()
            .enumerate()
        {
            let entry = store
                .append(
                    &session_id,
                    EntryKind::Message {
                        message: msg.clone(),
                    },
                )
                .unwrap();
            if msg_offset == 1 {
                if batch_idx == 0 {
                    first_entry_id = entry.id;
                } else {
                    second_entry_id = entry.id;
                }
            }
            messages.push(msg);
        }
    }
    assert_ne!(first_entry_id, second_entry_id);

    let projector = RuntimeRequestProjector::new(
        Arc::clone(&store),
        Arc::new(Mutex::new(session_id.clone())),
        5,
    )
    .with_idle_cache_ttl(None)
    .with_soft_limit_tokens(Some(100))
    .with_microcompact_config(MicroCompactionConfig {
        keep_batches: 1,
        max_tool_result_chars: 250,
        min_savings_tokens: 100,
        auto_pressure_enabled: true,
        ..MicroCompactionConfig::default()
    });
    let specs = [tool_spec("reader", true, ResultCompactability::Default)];
    let prompt = SystemPrompt::default();
    let params = ModelParams::default();

    // Turn 1: soft_limit triggers microcompact on batch 0 while keeping batch 1 verbatim.
    let p1 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &specs,
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let r1 = projector.last_report().unwrap();
    assert_eq!(r1.microcompacted_count, 1);

    let first_text = tool_result_text(&p1[2]);
    assert!(first_text.contains("FIRST_HEAD_"), "{first_text}");
    assert!(first_text.contains("[microcompacted:"), "{first_text}");
    assert!(
        first_text.contains(&format!("entry:{first_entry_id}")),
        "first compacted result must cite its own entry id {first_entry_id}, got: {first_text}"
    );
    assert!(
        !first_text.contains(&second_entry_id),
        "first compacted result must not cite second entry id: {first_text}"
    );
    // Batch 1 (reusing "dup-call") MUST remain 100% verbatim!
    assert_eq!(tool_result_text(&p1[4]), body_second);

    // Turn 2 (within same epoch, replaying frozen overrides):
    // Batch 1 MUST NOT be overwritten by batch 0's frozen override!
    projector.set_soft_limit_tokens(None);
    messages.push(Message::user("follow up"));
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: messages.last().unwrap().clone(),
            },
        )
        .unwrap();
    let p2 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &specs,
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let r2 = projector.last_report().unwrap();
    assert_eq!(r2.context_epoch, r1.context_epoch);
    assert_eq!(r2.first_unexpected_divergence, None);
    assert_eq!(r2.microcompacted_count, 1);
    assert_eq!(p2[2], p1[2], "batch 0 frozen override must stay stable");
    assert_eq!(
        tool_result_text(&p2[4]),
        body_second,
        "reused tool_call_id in batch 1 must never be clobbered by batch 0's frozen override"
    );
}

#[test]
fn max_images_one_zero_one_restores_image_and_bumps_context_epoch() {
    let projector = RuntimeRequestProjector::standalone(1).with_idle_cache_ttl(None);
    let prompt = SystemPrompt::default();
    let params = ModelParams::default();
    let messages = vec![image_message("photo-1"), Message::assistant_text("seen")];

    // Step 1: max_images = 1 -> image present, epoch 1.
    let p1 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &[],
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let r1 = projector.last_report().unwrap();
    assert_eq!(r1.context_epoch, 1);
    assert_eq!(r1.omitted_media_count, 0);
    assert!(
        p1[0]
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Media { .. }))
    );

    // Step 2: max_images = 0 -> image omitted -> epoch bumps to 2.
    projector.set_max_context_images(0);
    let p2 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &[],
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let r2 = projector.last_report().unwrap();
    assert_eq!(r2.context_epoch, 2);
    assert_eq!(
        r2.epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );
    assert_eq!(r2.omitted_media_count, 1);
    assert!(
        !p2[0]
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Media { .. }))
    );

    // Step 3: max_images = 1 -> image restored -> previously sent prefix bytes
    // diverged -> MUST bump epoch to 3!
    projector.set_max_context_images(1);
    let p3 = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &[],
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let r3 = projector.last_report().unwrap();
    assert_eq!(
        r3.context_epoch, 3,
        "restoring a previously omitted image must bump ContextEpoch"
    );
    assert_eq!(
        r3.epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );
    assert_eq!(r3.omitted_media_count, 0);
    assert!(
        p3[0]
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Media { .. }))
    );
}

#[test]
fn tool_tail_append_combined_with_message_prefix_divergence_bumps_context_epoch() {
    let projector = RuntimeRequestProjector::standalone(5).with_idle_cache_ttl(None);
    let prompt = SystemPrompt::default();
    let params = ModelParams::default();
    let tool_a = ToolDefinition {
        name: "alpha".to_string(),
        description: "alpha tool".to_string(),
        parameters: json!({"type": "object"}),
    };
    let tool_b = ToolDefinition {
        name: "beta".to_string(),
        description: "beta tool".to_string(),
        parameters: json!({"type": "object"}),
    };

    let msgs1 = vec![Message::user("original message")];
    projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &msgs1,
                system_prompt: &prompt,
                tools: std::slice::from_ref(&tool_a),
                tool_specs: &[],
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    assert_eq!(projector.last_report().unwrap().context_epoch, 1);

    // Tail-append `tool_b` AND simultaneously mutate the earlier S2 message.
    // Tool tail-append MUST NOT mask the S2 prefix divergence!
    let msgs2 = vec![Message::user("mutated earlier message")];
    projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &msgs2,
                system_prompt: &prompt,
                tools: &[tool_a, tool_b],
                tool_specs: &[],
                params: &params,
                compaction_attempt: 0,
            },
        )
        .unwrap();
    let r2 = projector.last_report().unwrap();
    assert_eq!(
        r2.context_epoch, 2,
        "S2 message divergence alongside tool tail-append must bump ContextEpoch"
    );
    assert_eq!(
        r2.epoch_switch_reason,
        Some(EpochSwitchReason::PrefixDiverged)
    );
    assert!(r2.first_unexpected_divergence.is_some());
}

#[test]
fn standalone_projector_honors_result_compactability_and_defaults_unknown_tools_protected() {
    let sha = "ef".repeat(32);
    let receipt = |tag: &str| {
        format!(
            "{tag}_{}_END\n[output truncated: showing 3000 of 9000 chars; handle blob:{sha}]",
            "Z".repeat(3_000)
        )
    };

    let mut messages = vec![Message::user("start")];
    messages.push(Message::assistant(vec![
        ContentBlock::tool_call("c-prot", "protected_tool", json!({})),
        ContentBlock::tool_call("c-mut", "default_mutating", json!({})),
        ContentBlock::tool_call("c-unk", "unknown_unlisted", json!({})),
        ContentBlock::tool_call("c-ro", "readonly_tool", json!({})),
        ContentBlock::tool_call("c-comp", "explicit_compactable", json!({})),
    ]));
    messages.push(Message::tool_results(vec![
        ContentBlock::tool_result(
            "c-prot",
            Some("protected_tool".to_string()),
            vec![ContentBlock::text(receipt("PROT"))],
            false,
        ),
        ContentBlock::tool_result(
            "c-mut",
            Some("default_mutating".to_string()),
            vec![ContentBlock::text(receipt("MUT"))],
            false,
        ),
        ContentBlock::tool_result(
            "c-unk",
            Some("unknown_unlisted".to_string()),
            vec![ContentBlock::text(receipt("UNK"))],
            false,
        ),
        ContentBlock::tool_result(
            "c-ro",
            Some("readonly_tool".to_string()),
            vec![ContentBlock::text(receipt("RO"))],
            false,
        ),
        ContentBlock::tool_result(
            "c-comp",
            Some("explicit_compactable".to_string()),
            vec![ContentBlock::text(receipt("COMP"))],
            false,
        ),
    ]));
    for msg in make_tool_batch("c-recent", "readonly_tool", "tiny") {
        messages.push(msg);
    }

    let specs = vec![
        tool_spec("protected_tool", true, ResultCompactability::Protected),
        tool_spec("default_mutating", false, ResultCompactability::Default),
        tool_spec("readonly_tool", true, ResultCompactability::Default),
        tool_spec(
            "explicit_compactable",
            false,
            ResultCompactability::Compactable,
        ),
    ];
    let defs: Vec<ToolDefinition> = specs.iter().map(ToolDefinition::from).collect();

    let projector = RuntimeRequestProjector::standalone(5)
        .with_soft_limit_tokens(Some(100))
        .with_microcompact_config(MicroCompactionConfig {
            keep_batches: 1,
            max_tool_result_chars: 300,
            min_savings_tokens: 100,
            auto_pressure_enabled: true,
            ..MicroCompactionConfig::default()
        });

    let projected = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &SystemPrompt::default(),
                tools: &defs,
                tool_specs: &specs,
                params: &ModelParams::default(),
                compaction_attempt: 0,
            },
        )
        .unwrap();

    assert_eq!(projected[2].content[0], messages[2].content[0]);
    assert_eq!(projected[2].content[1], messages[2].content[1]);
    assert_eq!(projected[2].content[2], messages[2].content[2]);
    assert_ne!(projected[2].content[3], messages[2].content[3]);
    assert_ne!(projected[2].content[4], messages[2].content[4]);
    assert_eq!(projector.last_report().unwrap().microcompacted_count, 2);
}

#[test]
fn media_cap_epoch_promotion_preserves_frozen_microcompact_overrides() {
    let projector = RuntimeRequestProjector::standalone(1)
        .with_media_hysteresis_slack(0)
        .with_soft_limit_tokens(Some(1))
        .with_microcompact_config(MicroCompactionConfig {
            keep_batches: 0,
            max_tool_result_chars: 32,
            min_savings_tokens: 1,
            auto_pressure_enabled: true,
            ..MicroCompactionConfig::default()
        });
    let prompt = SystemPrompt::default();
    let params = ModelParams::default();
    let specs = [tool_spec("read", true, ResultCompactability::Default)];

    let sha = "ab".repeat(32);
    let big_output = format!(
        "{}\n[output truncated: showing 200 of 900 chars; handle blob:{sha}]",
        "x".repeat(200)
    );
    let mut messages = vec![
        image_message("turn-1"),
        Message::assistant(vec![ContentBlock::tool_call("call-1", "read", json!({}))]),
        Message::tool_results(vec![ContentBlock::tool_result(
            "call-1",
            Some("read".to_string()),
            vec![ContentBlock::text(big_output)],
            false,
        )]),
        Message::user("turn-2"),
    ];

    let first = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &specs,
                params: &params,
                compaction_attempt: 0,
            },
        )
        .expect("first projection");
    let first_report = projector.last_report().expect("first report");
    assert_eq!(first_report.context_epoch, 1);
    assert_eq!(first_report.microcompacted_count, 1);
    assert_eq!(first_report.omitted_media_count, 0);

    messages.push(Message::assistant(vec![ContentBlock::text("ack")]));
    messages.push(image_message("turn-3"));
    let second = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &specs,
                params: &params,
                compaction_attempt: 0,
            },
        )
        .expect("second projection");
    let second_report = projector.last_report().expect("second report");
    assert_eq!(second_report.context_epoch, 2);
    assert_eq!(
        second_report.epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );
    assert_eq!(second_report.omitted_media_count, 1);
    assert_eq!(second_report.microcompacted_count, 1);
    assert_eq!(second[2], first[2]);

    messages.push(Message::assistant(vec![ContentBlock::text("ack-2")]));
    messages.push(Message::user("turn-4"));
    let third = projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                tool_specs: &specs,
                params: &params,
                compaction_attempt: 0,
            },
        )
        .expect("third projection");
    let third_report = projector.last_report().expect("third report");
    assert_eq!(third_report.context_epoch, 2);
    assert_eq!(third_report.epoch_switch_reason, None);
    assert_eq!(third_report.first_unexpected_divergence, None);
    assert_eq!(third_report.microcompacted_count, 1);
    assert_eq!(third[2], first[2]);
}
