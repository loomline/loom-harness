mod subagent_support;

use std::sync::Arc;
use std::time::Duration;

use loom_coding_agent::config::SubagentDefinitionConfig;
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, Message, Role, StopReason, Usage,
};
use loom_session::{EntryKind, SubagentNotificationKind};
use loom_subagent::{ChildContextManifest, ChildRunSpec, ChildSessionMode, ChildSessionSpec};
use loom_testing::ScriptedProvider;
use serde_json::json;

use subagent_support::{
    RoutingProvider, add_child_model_definition, assistant_calls, assistant_text, load_entries,
    provider_error, run, test_config, tool_result_text, wait_for_notification, workspace,
};

#[tokio::test]
async fn resumed_child_microcompacts_by_batch_preserving_error_root_cause_and_entry_handles() {
    let (_dir, ws) = workspace();
    let config = test_config();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text(
        "resumed child done",
    )]));
    let session = CodingSession::new_with_provider(&ws, config, provider.clone()).unwrap();
    let host = session.subagent_host();
    let definition = host.resolve_definition("general-purpose").unwrap();
    let spec = ChildSessionSpec::new(session.session_id().to_string(), ChildSessionMode::Fresh)
        .with_definition(definition.clone());
    let handle = host.spawn_child_with_worktree(spec, false).await.unwrap();
    let child_id = handle.child_session_id;
    let store = session.store();

    // Seed batch 0 (oldest): one large error tool result AND one large non-error `read` result.
    store
        .append(
            &child_id,
            EntryKind::Message {
                message: Message::user("initial turn"),
            },
        )
        .unwrap();
    store
        .append(
            &child_id,
            EntryKind::Message {
                message: Message {
                    provenance: None,
                    provider: None,
                    model: None,
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::tool_call(
                            "call_err_0",
                            "bash",
                            json!({"command": "cargo test"}),
                        ),
                        ContentBlock::tool_call("call_ok_0", "read", json!({"path": "a.rs"})),
                    ],
                    stop_reason: Some(StopReason::ToolUse),
                    usage: Some(Usage::default()),
                },
            },
        )
        .unwrap();
    let long_error = format!(
        "{}\nROOT_CAUSE_SENTINEL: E0308 mismatched types at src/lib.rs:99",
        "verbose compiler frame line\n".repeat(140)
    );
    let long_ok = format!(
        "OK_HEAD_SENTINEL\n{}\nOK_TAIL_SENTINEL",
        "readable source code line\n".repeat(1_600)
    );
    let old_result_entry = store
        .append(
            &child_id,
            EntryKind::Message {
                message: Message::tool_results(vec![
                    ContentBlock::tool_result(
                        "call_err_0",
                        Some("bash".to_string()),
                        vec![ContentBlock::text(long_error)],
                        true,
                    ),
                    ContentBlock::tool_result(
                        "call_ok_0",
                        Some("read".to_string()),
                        vec![ContentBlock::text(long_ok)],
                        false,
                    ),
                ]),
            },
        )
        .unwrap();
    store
        .append(
            &child_id,
            EntryKind::Message {
                message: Message::assistant_text("analyzed batch 0"),
            },
        )
        .unwrap();

    // Seed 5 more recent tool batches (batches 1..=5) so batch 0 falls outside
    // DEFAULT_MICROCOMPACT_KEEP_BATCHES (5) while staying inside modern batch logic.
    for idx in 1..=5 {
        let call_id = format!("call_recent_{idx}");
        store
            .append(
                &child_id,
                EntryKind::Message {
                    message: Message::user(format!("turn {idx}")),
                },
            )
            .unwrap();
        store
            .append(
                &child_id,
                EntryKind::Message {
                    message: Message {
                        provenance: None,
                        provider: None,
                        model: None,
                        role: Role::Assistant,
                        content: vec![ContentBlock::tool_call(
                            call_id.clone(),
                            "read",
                            json!({"path": format!("f{idx}.rs")}),
                        )],
                        stop_reason: Some(StopReason::ToolUse),
                        usage: Some(Usage::default()),
                    },
                },
            )
            .unwrap();
        store
            .append(
                &child_id,
                EntryKind::Message {
                    message: Message::tool_results(vec![ContentBlock::tool_result(
                        call_id,
                        Some("read".to_string()),
                        vec![ContentBlock::text(format!("recent content {idx}"))],
                        false,
                    )]),
                },
            )
            .unwrap();
        store
            .append(
                &child_id,
                EntryKind::Message {
                    message: Message::assistant_text(format!("done {idx}")),
                },
            )
            .unwrap();
    }

    let resume_spec = ChildRunSpec::new(child_id, definition, 1, "continue", 4, None);
    host.resume_child_with_worktree(&resume_spec, CancellationToken::new(), None)
        .await
        .unwrap();

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let mut err_text = None;
    let mut ok_text = None;
    for msg in &requests[0].messages {
        for block in &msg.content {
            if let ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } = block
            {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if tool_call_id == "call_err_0" {
                    err_text = Some(text);
                } else if tool_call_id == "call_ok_0" {
                    ok_text = Some(text);
                }
            }
        }
    }
    let err_text = err_text.expect("error tool result present in resumed request");
    assert!(
        err_text.contains("ROOT_CAUSE_SENTINEL: E0308 mismatched types at src/lib.rs:99"),
        "error tool result trailing root cause must survive resume microcompact: {err_text}"
    );
    assert!(
        !err_text.contains("[truncated]"),
        "error tool result must not be head-truncated by legacy microcompact: {err_text}"
    );

    let ok_text = ok_text.expect("compactable read tool result present in resumed request");
    assert!(
        ok_text.contains("[microcompacted:"),
        "old compactable read result should use modern batch microcompact footer: {ok_text}"
    );
    assert!(
        ok_text.contains(&format!("entry:{}", old_result_entry.id)),
        "old compactable read result must include entry:<id> recovery handle: {ok_text}"
    );
    assert!(
        ok_text.contains("OK_TAIL_SENTINEL"),
        "head+tail microcompact must preserve tail preview: {ok_text}"
    );
}

#[tokio::test]
async fn subagent_durable_compaction_clears_skill_load_cache() {
    let (_dir, ws) = workspace();
    let skill_dir = ws.join(".loom/skills/audit-guide");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: audit-guide\ndescription: Audit checklist\n---\nAUDIT-GUIDE-FULL-BODY-SENTINEL\nStep 1: verify invariants.\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("bulk.txt"),
        "bulk payload line for triggering durable compaction 0123456789\n".repeat(160),
    )
    .unwrap();

    let mut config = test_config();
    config.trust_project = true;
    config.compaction = Some(loom_coding_agent::config::CompactionSettings {
        reserve_ratio: None,
        keep_turns: None,
        keep_recent_tokens: Some(100),
    });
    // Small context window so durable compaction triggers inside the child after
    // loading the skill and reading bulk.txt.
    if let Some(override_cfg) = config.models.get_mut("test-model") {
        override_cfg.context_window = Some(3_000);
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Child turn 1: first load of audit-guide -> full body.
        assistant_calls(vec![(
            "call_skill_1",
            "skill",
            json!({"name": "audit-guide"}),
        )]),
        // Child turn 2: second load before compaction -> deduped, plus read bulk.txt to cross threshold.
        assistant_calls(vec![
            ("call_skill_2", "skill", json!({"name": "audit-guide"})),
            ("call_bulk", "read", json!({"path": "bulk.txt"})),
        ]),
        // Summarizer response when CompactionMiddleware triggers durable compaction.
        assistant_text("Compacted child session summary"),
        // Child turn 3 (post-compaction): reload audit-guide -> MUST return full body, not dedupe stub!
        assistant_calls(vec![(
            "call_skill_3",
            "skill",
            json!({"name": "audit-guide"}),
        )]),
        // Second summarizer response when bulk.txt rotates out before final reply.
        assistant_text("Compacted child session summary 2"),
        // Child turn 4: finish.
        assistant_text("child done"),
    ]));

    let session = CodingSession::new_with_provider(&ws, config, provider.clone()).unwrap();
    let host = session.subagent_host();
    let definition = host.resolve_definition("general-purpose").unwrap();
    let spec = ChildSessionSpec::new(session.session_id().to_string(), ChildSessionMode::Fresh)
        .with_definition(definition.clone());
    let handle = host.spawn_child_with_worktree(spec, false).await.unwrap();
    let child_id = handle.child_session_id;

    let run_spec = ChildRunSpec::new(child_id.clone(), definition, 1, "run audit", 8, None);
    host.run_child_with_worktree(&run_spec, false, CancellationToken::new(), None)
        .await
        .unwrap();

    let entries = load_entries(&session.store(), &child_id);
    assert!(
        entries
            .iter()
            .any(|entry| matches!(entry, EntryKind::Compaction { .. })),
        "durable compaction must have occurred inside child run"
    );

    let loaded = session.store().load(&child_id).unwrap();
    let mut results_by_id = std::collections::HashMap::new();
    for entry in &loaded.entries {
        if let EntryKind::Message { message } = &entry.kind {
            for block in &message.content {
                if let ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } = block
                {
                    let text = content
                        .iter()
                        .filter_map(|inner| match inner {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    results_by_id.insert(tool_call_id.clone(), text);
                }
            }
        }
    }

    let first = results_by_id.get("call_skill_1").expect("first skill load");
    assert!(first.contains("AUDIT-GUIDE-FULL-BODY-SENTINEL"), "{first}");

    let second = results_by_id
        .get("call_skill_2")
        .expect("second skill load");
    assert!(
        second.contains("already loaded in this session"),
        "expected dedupe before compaction: {second}"
    );

    let third = results_by_id
        .get("call_skill_3")
        .expect("post-compaction skill load");
    assert!(
        third.contains("AUDIT-GUIDE-FULL-BODY-SENTINEL"),
        "post-compaction skill load must return full body instead of stale dedupe stub: {third}"
    );
    assert!(
        !third.contains("already loaded in this session"),
        "stale dedupe stub returned after durable compaction: {third}"
    );
}

#[tokio::test]
async fn narrowed_return_budget_enforced_across_all_four_return_paths() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    let def_budget = 500;
    let manifest_budget = 420;
    add_child_model_definition(
        &mut config,
        "tight-worker",
        "worker-model",
        SubagentDefinitionConfig {
            description: "worker with narrowed return budget".to_string(),
            model: Some("worker-model".to_string()),
            return_budget: Some(def_budget),
            ..SubagentDefinitionConfig::default()
        },
    );

    let huge_output = format!(
        "HEAD-REPORT {} TAIL-REPORT",
        "verbose finding line 0123456789 ".repeat(400)
    );
    let huge_error = format!(
        "{}\nFINAL_ERROR_ROOT_CAUSE: socket reset at worker.rs:77",
        "stack frame noise 0123456789\n".repeat(350)
    );

    let provider = Arc::new(RoutingProvider::new());
    // Path 1 (foreground delegate): parent delegates with manifest return_budget = 420.
    provider.push_calls(
        "test-model",
        vec![(
            "call_fg",
            "delegate",
            json!({
                "prompt": "fg work",
                "subagent": "tight-worker",
                "return_budget": manifest_budget,
            }),
        )],
    );
    provider.push_text("worker-model", &huge_output);
    provider.push_text("test-model", "fg handled");

    let mut session = CodingSession::new_with_provider(&ws, config, provider.clone()).unwrap();
    assert_eq!(run(&mut session, "run fg").await, AgentEndReason::Completed);
    let fg_text = tool_result_text(&session, "delegate");
    assert!(
        fg_text.chars().count() <= manifest_budget,
        "foreground delegate exceeded narrowed manifest budget {manifest_budget}: {} chars",
        fg_text.chars().count()
    );
    assert!(fg_text.contains("blob:"), "{fg_text}");

    let host = session.subagent_host();
    let store = session.store();
    let parent_id = session.session_id().to_string();
    let definition = host.resolve_definition("tight-worker").unwrap();

    // Path 2 (background completion notification): narrowed by definition + manifest (420).
    provider.push_text("worker-model", &huge_output);
    let bg_spec = ChildSessionSpec::new(parent_id.clone(), ChildSessionMode::Fresh)
        .with_definition(definition.clone())
        .with_context_manifest(
            ChildContextManifest::new("bg work").with_return_budget(manifest_budget),
        );
    let bg_handle = host
        .delegate_background(bg_spec, "bg work", false, None)
        .await
        .unwrap();
    let completed = wait_for_notification(
        &store,
        &parent_id,
        SubagentNotificationKind::Completed,
        Duration::from_secs(5),
    )
    .await;
    let completed_text = match completed {
        EntryKind::SubagentNotification { text, .. } => text,
        other => panic!("unexpected entry: {other:?}"),
    };
    assert!(
        completed_text.chars().count() <= manifest_budget,
        "background notification exceeded narrowed budget {manifest_budget}: {} chars",
        completed_text.chars().count()
    );
    assert!(completed_text.contains("blob:"), "{completed_text}");

    // Path 3 (report_to_parent / child send_message to parent): narrowed by definition + manifest (420).
    host.report_to_parent(&bg_handle.child_session_id, &huge_output)
        .unwrap();
    let reported = wait_for_notification(
        &store,
        &parent_id,
        SubagentNotificationKind::Message,
        Duration::from_secs(5),
    )
    .await;
    let reported_text = match reported {
        EntryKind::SubagentNotification { text, .. } => text,
        other => panic!("unexpected entry: {other:?}"),
    };
    assert!(
        reported_text.chars().count() <= manifest_budget,
        "report_to_parent exceeded narrowed budget {manifest_budget}: {} chars (text: {reported_text})",
        reported_text.chars().count()
    );
    assert!(reported_text.contains("blob:"), "{reported_text}");

    // Also verify definition-only narrowing on report_to_parent (no manifest return_budget -> 500).
    let def_only_spec = ChildSessionSpec::new(parent_id.clone(), ChildSessionMode::Fresh)
        .with_definition(definition.clone());
    let def_only_handle = host
        .spawn_child_with_worktree(def_only_spec, false)
        .await
        .unwrap();
    host.report_to_parent(&def_only_handle.child_session_id, &huge_output)
        .unwrap();
    let def_only_entry = load_entries(&store, &parent_id)
        .into_iter()
        .rev()
        .find_map(|entry| match entry {
            EntryKind::SubagentNotification {
                child_session_id,
                kind: SubagentNotificationKind::Message,
                text,
                ..
            } if child_session_id == def_only_handle.child_session_id => Some(text),
            _ => None,
        })
        .expect("definition-only report_to_parent notification");
    assert!(
        def_only_entry.chars().count() <= def_budget,
        "report_to_parent exceeded definition return_budget {def_budget}: {} chars",
        def_only_entry.chars().count()
    );

    // Path 4 (background failure notification): narrowed by definition + manifest (420) + keeps root cause.
    provider.push("worker-model", provider_error(&huge_error));
    let fail_spec = ChildSessionSpec::new(parent_id.clone(), ChildSessionMode::Fresh)
        .with_definition(definition)
        .with_context_manifest(
            ChildContextManifest::new("fail work").with_return_budget(manifest_budget),
        );
    let _fail_handle = host
        .delegate_background(fail_spec, "fail work", false, None)
        .await
        .unwrap();
    let failed = wait_for_notification(
        &store,
        &parent_id,
        SubagentNotificationKind::Failed,
        Duration::from_secs(5),
    )
    .await;
    let failed_text = match failed {
        EntryKind::SubagentNotification { text, .. } => text,
        other => panic!("unexpected entry: {other:?}"),
    };
    assert!(
        failed_text.chars().count() <= manifest_budget,
        "failure notification exceeded narrowed budget {manifest_budget}: {} chars",
        failed_text.chars().count()
    );
    assert!(
        failed_text.contains("FINAL_ERROR_ROOT_CAUSE: socket reset at worker.rs:77"),
        "failure notification must preserve trailing root cause: {failed_text}"
    );
    assert!(
        failed_text.contains("blob:"),
        "failure notification must preserve spilled blob handle: {failed_text}"
    );
}

#[tokio::test]
async fn timeout_wrapped_compactable_tool_microcompacts_on_subagent_resume() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    config.tools.default_timeout_ms = Some(5_000);
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text(
        "resumed with timeout",
    )]));
    let session = CodingSession::new_with_provider(&ws, config, provider.clone()).unwrap();
    let host = session.subagent_host();
    let definition = host.resolve_definition("general-purpose").unwrap();
    let spec = ChildSessionSpec::new(session.session_id().to_string(), ChildSessionMode::Fresh)
        .with_definition(definition.clone());
    let handle = host.spawn_child_with_worktree(spec, false).await.unwrap();
    let child_id = handle.child_session_id;
    let store = session.store();

    // Seed batch 0 with a large non-error `bash` result (non-read-only,
    // explicitly ResultCompactability::Compactable, wrapped in TimeoutTool).
    store
        .append(
            &child_id,
            EntryKind::Message {
                message: Message::user("initial bash turn"),
            },
        )
        .unwrap();
    store
        .append(
            &child_id,
            EntryKind::Message {
                message: Message {
                    provenance: None,
                    provider: None,
                    model: None,
                    role: Role::Assistant,
                    content: vec![ContentBlock::tool_call(
                        "call_bash_0",
                        "bash",
                        json!({"command": "echo log"}),
                    )],
                    stop_reason: Some(StopReason::ToolUse),
                    usage: Some(Usage::default()),
                },
            },
        )
        .unwrap();
    let long_bash = format!(
        "BASH_HEAD_MARKER\n{}\nBASH_TAIL_MARKER",
        "stdout line 0123456789abcdef\n".repeat(1_300)
    );
    let bash_entry = store
        .append(
            &child_id,
            EntryKind::Message {
                message: Message::tool_results(vec![ContentBlock::tool_result(
                    "call_bash_0",
                    Some("bash".to_string()),
                    vec![ContentBlock::text(long_bash)],
                    false,
                )]),
            },
        )
        .unwrap();
    store
        .append(
            &child_id,
            EntryKind::Message {
                message: Message::assistant_text("checked bash"),
            },
        )
        .unwrap();

    // Add 5 newer batches so batch 0 falls outside keep_batches (5).
    for idx in 1..=5 {
        let call_id = format!("call_recent_bash_{idx}");
        store
            .append(
                &child_id,
                EntryKind::Message {
                    message: Message::user(format!("turn {idx}")),
                },
            )
            .unwrap();
        store
            .append(
                &child_id,
                EntryKind::Message {
                    message: Message {
                        provenance: None,
                        provider: None,
                        model: None,
                        role: Role::Assistant,
                        content: vec![ContentBlock::tool_call(
                            call_id.clone(),
                            "bash",
                            json!({"command": "echo ok"}),
                        )],
                        stop_reason: Some(StopReason::ToolUse),
                        usage: Some(Usage::default()),
                    },
                },
            )
            .unwrap();
        store
            .append(
                &child_id,
                EntryKind::Message {
                    message: Message::tool_results(vec![ContentBlock::tool_result(
                        call_id,
                        Some("bash".to_string()),
                        vec![ContentBlock::text(format!("ok {idx}"))],
                        false,
                    )]),
                },
            )
            .unwrap();
        store
            .append(
                &child_id,
                EntryKind::Message {
                    message: Message::assistant_text(format!("done {idx}")),
                },
            )
            .unwrap();
    }

    let resume_spec = ChildRunSpec::new(child_id, definition, 1, "continue", 4, None);
    host.resume_child_with_worktree(&resume_spec, CancellationToken::new(), None)
        .await
        .unwrap();

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let bash_text = requests[0]
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == "call_bash_0" => Some(
                content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .expect("old bash tool result present");
    assert!(
        bash_text.contains("[microcompacted:"),
        "TimeoutTool must preserve ResultCompactability::Compactable for bash: {bash_text}"
    );
    assert!(
        bash_text.contains(&format!("entry:{}", bash_entry.id)),
        "microcompacted bash result must keep entry:<id> handle: {bash_text}"
    );
    assert!(
        bash_text.contains("BASH_TAIL_MARKER"),
        "microcompacted bash result must keep tail preview: {bash_text}"
    );
}
