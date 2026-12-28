use std::fs;
use std::path::{Path, PathBuf};

use loom_core::{
    ContentBlock, ErrorKind, ExecutionRef, InteractionKind, InteractionResolution, Message,
    OperationIntentRecord, OperationOutcomeRecord, OperationOutcomeStatus, PendingInteraction,
    ReplaySafety, Role, SuspensionRequest, ToolResult, normalize_request_messages,
};
use loom_session::{
    EntryErasureRequest, EntryKind, FileSessionStore, HistorySearchOptions,
    REDACTED_CONTENT_PLACEHOLDER, SessionStore, pending_interactions, pending_suspensions,
    read_session_entry_page, search_session_history,
};
use serde_json::json;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn file_session_store_erases_entries_durably_and_preserves_tool_pairing() {
    let dir = TempDirGuard::new("loom-session-erase");
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = &created.id;

    let user_entry = store
        .append(
            id,
            EntryKind::Message {
                message: Message::user("please inspect SECRET_USER_TOKEN_999"),
            },
        )
        .unwrap();
    let assistant_entry = store
        .append(
            id,
            EntryKind::Message {
                message: Message::assistant(vec![ContentBlock::tool_call(
                    "call-secret-1",
                    "read_file",
                    json!({"path": "secrets.env"}),
                )]),
            },
        )
        .unwrap();
    let outcome_entry = store
        .append(
            id,
            EntryKind::OperationOutcome {
                outcome: OperationOutcomeRecord {
                    execution: ExecutionRef::default(),
                    tool_call_id: "call-secret-1".to_string(),
                    tool_name: "read_file".to_string(),
                    attempt: 1,
                    status: OperationOutcomeStatus::Completed,
                    result: Some(ToolResult::text("API_KEY=SECRET_TOOL_PAYLOAD_777")),
                    error_kind: None,
                    artifacts: Vec::new(),
                    suspension: None,
                },
            },
        )
        .unwrap();
    let tool_entry = store
        .append(
            id,
            EntryKind::Message {
                message: Message::tool_results(vec![ContentBlock::tool_result(
                    "call-secret-1",
                    Some("read_file".to_string()),
                    vec![ContentBlock::text("API_KEY=SECRET_TOOL_PAYLOAD_777")],
                    false,
                )]),
            },
        )
        .unwrap();
    let final_assistant = store
        .append(
            id,
            EntryKind::Message {
                message: Message::assistant_text("I checked the file."),
            },
        )
        .unwrap();

    // Verify both secrets are initially visible via project, read_entry, and search.
    let before = store.load(id).unwrap();
    assert!(
        read_session_entry_page(&before, &user_entry.id, 0, 4096)
            .unwrap()
            .content
            .contains("SECRET_USER_TOKEN_999")
    );
    assert!(
        read_session_entry_page(&before, &tool_entry.id, 0, 4096)
            .unwrap()
            .content
            .contains("SECRET_TOOL_PAYLOAD_777")
    );
    assert_eq!(
        search_session_history(
            &before,
            &HistorySearchOptions::new("SECRET_TOOL_PAYLOAD_777")
        )
        .unwrap()
        .len(),
        1
    );

    // Erase the user entry and the tool result entry with an explicit reason.
    let result = store
        .erase_entries(
            id,
            None,
            EntryErasureRequest::new("GDPR / secret exposure purge")
                .with_entry_ids(vec![user_entry.id.clone(), tool_entry.id.clone()])
                .with_erased_at_ms(Some(1_700_000_000_000)),
        )
        .unwrap();
    assert_eq!(
        result.erased_entry_ids,
        vec![user_entry.id.clone(), tool_entry.id.clone()]
    );
    assert!(matches!(
        result.audit_entry.kind,
        EntryKind::SecurityErasure {
            ref reason,
            ref erased_entry_ids,
            erased_at_ms: Some(1_700_000_000_000),
            ..
        } if reason == "GDPR / secret exposure purge" && erased_entry_ids.len() == 2
    ));

    // Raw JSONL on disk must NOT contain any byte of the erased secrets.
    let raw_jsonl = fs::read_to_string(store.session_path(id)).unwrap();
    assert!(
        !raw_jsonl.contains("SECRET_USER_TOKEN_999"),
        "erased user secret leaked in JSONL on disk"
    );
    assert!(
        !raw_jsonl.contains("SECRET_TOOL_PAYLOAD_777"),
        "erased tool secret (or OperationOutcome copy) leaked in JSONL on disk"
    );
    assert!(raw_jsonl.contains("GDPR / secret exposure purge"));

    // Reopen from disk via a fresh store instance: commit hashes & parent chain validate.
    let reopened_store = FileSessionStore::new(dir.path());
    let reopened = reopened_store.load(id).unwrap();
    assert!(reopened.get(&assistant_entry.id).is_some());
    assert!(reopened.get(&outcome_entry.id).is_some());
    assert!(reopened.get(&final_assistant.id).is_some());
    assert!(reopened.get(&result.audit_entry.id).is_some());

    // Erased content is gone from project(), read_session_entry_page(), and search_session_history().
    let mut projected = reopened.project().unwrap();
    let projected_json = serde_json::to_string(&projected).unwrap();
    assert!(!projected_json.contains("SECRET_USER_TOKEN_999"));
    assert!(!projected_json.contains("SECRET_TOOL_PAYLOAD_777"));
    assert!(projected_json.contains(REDACTED_CONTENT_PLACEHOLDER));

    assert!(
        search_session_history(
            &reopened,
            &HistorySearchOptions::new("SECRET_USER_TOKEN_999")
        )
        .unwrap()
        .is_empty()
    );
    assert!(
        search_session_history(
            &reopened,
            &HistorySearchOptions::new("SECRET_TOOL_PAYLOAD_777")
        )
        .unwrap()
        .is_empty()
    );

    let user_page = read_session_entry_page(&reopened, &user_entry.id, 0, 4096).unwrap();
    assert_eq!(user_page.content, REDACTED_CONTENT_PLACEHOLDER);
    let tool_page = read_session_entry_page(&reopened, &tool_entry.id, 0, 4096).unwrap();
    assert!(!tool_page.content.contains("SECRET_TOOL_PAYLOAD_777"));
    assert!(tool_page.content.contains(REDACTED_CONTENT_PLACEHOLDER));

    // Normalized messages preserve valid tool_call/tool_result pairing with zero synthetic errors.
    normalize_request_messages(&mut projected);
    let tool_msg = projected
        .iter()
        .find(|m| m.role == Role::Tool)
        .expect("paired tool message must survive erasure");
    assert_eq!(tool_msg.content.len(), 1);
    match &tool_msg.content[0] {
        ContentBlock::ToolResult {
            tool_call_id,
            tool_name,
            content,
            is_error,
            synthetic,
            failure,
        } => {
            assert_eq!(tool_call_id, "call-secret-1");
            assert_eq!(tool_name.as_deref(), Some("read_file"));
            assert!(!is_error);
            assert!(!synthetic, "paired tool result must not become synthetic");
            assert!(failure.is_none(), "erased tool result must clear failure");
            assert_eq!(
                content,
                &vec![ContentBlock::text(REDACTED_CONTENT_PLACEHOLDER)]
            );
        }
        other => panic!("expected ToolResult block, got {other:?}"),
    }
}

#[test]
fn erase_entries_fails_closed_on_empty_reason_missing_entry_or_audit_entry_target() {
    let dir = TempDirGuard::new("loom-session-erase-fail");
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = &created.id;

    let entry = store
        .append(
            id,
            EntryKind::Message {
                message: Message::user("sensitive"),
            },
        )
        .unwrap();

    // Empty or whitespace reason fails closed.
    for reason in ["", "   ", "\t\n"] {
        let err = store
            .erase_entries(
                id,
                None,
                EntryErasureRequest::new(reason).with_entry_ids(vec![entry.id.clone()]),
            )
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidRequest);
    }

    // No targets fails closed.
    let err = store
        .erase_entries(id, None, EntryErasureRequest::new("valid reason"))
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);

    // Unknown entry id fails closed with NotFound and leaves existing entry intact.
    let err = store
        .erase_entries(
            id,
            None,
            EntryErasureRequest::new("valid reason")
                .with_entry_ids(vec!["does-not-exist".to_string()]),
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);

    // Erasing an audit entry itself fails closed.
    let erased = store
        .erase_entries(
            id,
            None,
            EntryErasureRequest::new("purge secret").with_entry_ids(vec![entry.id.clone()]),
        )
        .unwrap();
    let err = store
        .erase_entries(
            id,
            None,
            EntryErasureRequest::new("erase audit")
                .with_entry_ids(vec![erased.audit_entry.id.clone()]),
        )
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
}

#[test]
fn erasing_assistant_tool_call_scrubs_companion_pending_interaction_and_suspension_records() {
    let dir = TempDirGuard::new("loom-session-erase-toolcall");
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = &created.id;

    let assistant_entry = store
        .append(
            id,
            EntryKind::Message {
                message: Message::assistant(vec![ContentBlock::tool_call(
                    "call-secret-arg",
                    "deploy",
                    json!({"token": "SECRET_ARG_TOKEN_111"}),
                )]),
            },
        )
        .unwrap();
    let mut pending = PendingInteraction::new(
        "int-1",
        InteractionKind::ToolApproval {
            call_id: "call-secret-arg".to_string(),
            tool_name: "deploy".to_string(),
            arguments: json!({"token": "SECRET_ARG_TOKEN_111"}),
            reason: Some("SECRET_APPROVAL_REASON_222".to_string()),
            annotations: Default::default(),
        },
    );
    pending.suggestions = vec!["SECRET_SUGGESTION_333".to_string()];
    pending.scope_options = vec![loom_core::GrantScope::RuleAmendment {
        rule: "Bash(deploy *SECRET_SCOPE_RULE_888*)".to_string(),
    }];
    store
        .append(
            id,
            EntryKind::PendingInteraction {
                interaction: pending,
            },
        )
        .unwrap();
    store
        .append(
            id,
            EntryKind::OperationIntent {
                intent: OperationIntentRecord {
                    execution: ExecutionRef::default().for_operation("op-1"),
                    tool_call_id: "call-secret-arg".to_string(),
                    tool_name: "deploy".to_string(),
                    source_ordinal: 0,
                    attempt: 1,
                    argument_digest: "sha256:abc".to_string(),
                    arguments: Some(json!({"token": "SECRET_INTENT_ARG_777"})),
                    policy_fingerprint: None,
                    extension_generation: None,
                    replay_safety: ReplaySafety::NotReplaySafe,
                },
            },
        )
        .unwrap();
    store
        .append(
            id,
            EntryKind::SuspensionRecord {
                execution: ExecutionRef::default(),
                request: SuspensionRequest::ConfirmationRequired {
                    interaction_id: "susp-1".to_string(),
                    tool_call_id: "call-secret-arg".to_string(),
                    operation_id: "op-1".to_string(),
                    attempt: 1,
                    tool_name: "deploy".to_string(),
                    argument_digest: "sha256:abc".to_string(),
                    reason: "SECRET_SUSP_REASON_444".to_string(),
                    suggestions: vec!["SECRET_SUSP_SUGG_555".to_string()],
                    scope_options: vec!["Bash(deploy *SECRET_SUSP_SCOPE_999*)".to_string()],
                    remaining_timeout_ms: None,
                    extension_id: None,
                    extension_generation: None,
                    checkpoint: Some(json!({"api_key": "SECRET_CHECKPOINT_666"})),
                },
            },
        )
        .unwrap();

    store
        .erase_entries(
            id,
            None,
            EntryErasureRequest::new("scrub tool call secrets")
                .with_entry_ids(vec![assistant_entry.id.clone()]),
        )
        .unwrap();

    let raw_jsonl = fs::read_to_string(store.session_path(id)).unwrap();
    for secret in [
        "SECRET_ARG_TOKEN_111",
        "SECRET_APPROVAL_REASON_222",
        "SECRET_SUGGESTION_333",
        "SECRET_SUSP_REASON_444",
        "SECRET_SUSP_SUGG_555",
        "SECRET_CHECKPOINT_666",
        "SECRET_INTENT_ARG_777",
        "SECRET_SCOPE_RULE_888",
        "SECRET_SUSP_SCOPE_999",
    ] {
        assert!(
            !raw_jsonl.contains(secret),
            "secret {secret} leaked in JSONL after erasing assistant tool_call entry"
        );
    }
    let reopened = FileSessionStore::new(dir.path()).load(id).unwrap();
    assert!(reopened.get(&assistant_entry.id).is_some());
    let pending_scopes = reopened.entries.iter().filter_map(|e| match &e.kind {
        EntryKind::PendingInteraction { interaction } => Some(interaction.scope_options.len()),
        _ => None,
    });
    assert_eq!(pending_scopes.sum::<usize>(), 0);
}

#[test]
fn erasing_resolved_interaction_and_suspension_redacts_secrets_without_resurrecting_pending() {
    let dir = TempDirGuard::new("loom-session-erase-resolved");
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = &created.id;

    store
        .append(
            id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::new(
                    "int-user-1",
                    InteractionKind::UserInput {
                        prompt: "Enter API password".to_string(),
                        options: Vec::new(),
                        option_descriptions: Vec::new(),
                        multi_select: false,
                        questions: Vec::new(),
                    },
                ),
            },
        )
        .unwrap();
    let resolved_int = store
        .append(
            id,
            EntryKind::InteractionResolved {
                interaction_id: "int-user-1".to_string(),
                resolution: InteractionResolution::Answered {
                    answer: "SECRET_USER_ANSWER_999".to_string(),
                },
            },
        )
        .unwrap();

    store
        .append(
            id,
            EntryKind::SuspensionRecord {
                execution: ExecutionRef::default(),
                request: SuspensionRequest::UserInput {
                    interaction_id: "susp-user-1".to_string(),
                    tool_call_id: "call-u1".to_string(),
                    operation_id: "op-u1".to_string(),
                    attempt: 1,
                    prompt: "Enter MFA token".to_string(),
                    options: Vec::new(),
                    remaining_timeout_ms: None,
                    argument_digest: None,
                    extension_id: None,
                    extension_generation: None,
                    checkpoint: None,
                },
            },
        )
        .unwrap();
    let resolved_susp = store
        .append(
            id,
            EntryKind::SuspensionResolved {
                execution: ExecutionRef::default(),
                interaction_id: "susp-user-1".to_string(),
                resolution: InteractionResolution::Answered {
                    answer: "SECRET_SUSP_ANSWER_888".to_string(),
                },
                grant_ref: Some("SECRET_GRANT_TOKEN_777".to_string()),
            },
        )
        .unwrap();

    store
        .erase_entries(
            id,
            None,
            EntryErasureRequest::new("purge secret user answers")
                .with_entry_ids(vec![resolved_int.id.clone(), resolved_susp.id.clone()]),
        )
        .unwrap();

    let raw_jsonl = fs::read_to_string(store.session_path(id)).unwrap();
    for secret in [
        "SECRET_USER_ANSWER_999",
        "SECRET_SUSP_ANSWER_888",
        "SECRET_GRANT_TOKEN_777",
    ] {
        assert!(
            !raw_jsonl.contains(secret),
            "secret {secret} must be absent from disk JSONL"
        );
    }

    let reopened = FileSessionStore::new(dir.path()).load(id).unwrap();
    assert!(
        pending_interactions(&reopened).unwrap().is_empty(),
        "erasing InteractionResolved must not resurrect PendingInteraction as pending"
    );
    assert!(
        pending_suspensions(&reopened).unwrap().is_empty(),
        "erasing SuspensionResolved must not resurrect SuspensionRecord as pending"
    );
}

#[test]
fn direct_erasure_of_intent_or_suspension_scrubs_all_companion_attempts_and_digests() {
    for target_kind in ["intent", "suspension"] {
        let dir = TempDirGuard::new("loom-session-erase-direct-op");
        let store = FileSessionStore::new(dir.path());
        let created = store.create().unwrap();
        let id = &created.id;

        let exec = ExecutionRef::new(id, "runtime", "inv-1").for_operation("op-multi");
        let args1 = json!({"token": "SECRET_ATTEMPT1_ARGS"});
        let digest1 = loom_core::canonical_arguments_digest(&args1);
        let args2 = json!({"token": "SECRET_ATTEMPT2_ARGS"});
        let digest2 = loom_core::canonical_arguments_digest(&args2);

        let intent1 = store
            .append(
                id,
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: exec.clone(),
                        tool_call_id: "call-multi".to_string(),
                        tool_name: "deploy".to_string(),
                        source_ordinal: 0,
                        attempt: 1,
                        argument_digest: digest1.clone(),
                        arguments: Some(args1),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
            )
            .unwrap();
        let susp1 = store
            .append(
                id,
                EntryKind::SuspensionRecord {
                    execution: exec.clone(),
                    request: SuspensionRequest::ConfirmationRequired {
                        interaction_id: "susp-1".to_string(),
                        tool_call_id: "call-multi".to_string(),
                        operation_id: "op-multi".to_string(),
                        attempt: 1,
                        tool_name: "deploy".to_string(),
                        argument_digest: digest1.clone(),
                        reason: "SECRET_SUSP1_REASON".to_string(),
                        suggestions: vec![],
                        scope_options: vec![],
                        remaining_timeout_ms: None,
                        extension_id: None,
                        extension_generation: None,
                        checkpoint: Some(json!({"k": "SECRET_SUSP1_CP"})),
                    },
                },
            )
            .unwrap();
        store
            .append(
                id,
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: exec.clone(),
                        tool_call_id: "call-multi".to_string(),
                        tool_name: "deploy".to_string(),
                        source_ordinal: 0,
                        attempt: 2,
                        argument_digest: digest2.clone(),
                        arguments: Some(args2),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
            )
            .unwrap();
        store
            .append(
                id,
                EntryKind::OperationOutcome {
                    outcome: OperationOutcomeRecord {
                        execution: exec.clone(),
                        tool_call_id: "call-multi".to_string(),
                        tool_name: "deploy".to_string(),
                        attempt: 2,
                        status: OperationOutcomeStatus::Interrupted {
                            outcome_unknown: false,
                        },
                        result: None,
                        error_kind: None,
                        artifacts: Vec::new(),
                        suspension: Some(SuspensionRequest::UserInput {
                            interaction_id: "susp-2".to_string(),
                            tool_call_id: "call-multi".to_string(),
                            operation_id: "op-multi".to_string(),
                            attempt: 2,
                            prompt: "SECRET_OUTCOME_SUSP_PROMPT".to_string(),
                            options: vec![],
                            remaining_timeout_ms: None,
                            argument_digest: Some(digest2.clone()),
                            extension_id: None,
                            extension_generation: None,
                            checkpoint: Some(json!({"k": "SECRET_OUTCOME_CP"})),
                        }),
                    },
                },
            )
            .unwrap();
        store
            .append(
                id,
                EntryKind::SuspensionRecord {
                    execution: exec,
                    request: SuspensionRequest::ConfirmationRequired {
                        interaction_id: "susp-2".to_string(),
                        tool_call_id: "call-multi".to_string(),
                        operation_id: "op-multi".to_string(),
                        attempt: 2,
                        tool_name: "deploy".to_string(),
                        argument_digest: digest2.clone(),
                        reason: "SECRET_SUSP2_REASON".to_string(),
                        suggestions: vec![],
                        scope_options: vec![],
                        remaining_timeout_ms: None,
                        extension_id: None,
                        extension_generation: None,
                        checkpoint: Some(json!({"k": "SECRET_SUSP2_CP"})),
                    },
                },
            )
            .unwrap();
        store
            .append(
                id,
                EntryKind::PendingInteraction {
                    interaction: PendingInteraction::new(
                        "pi-1",
                        InteractionKind::ToolApproval {
                            call_id: "call-multi".to_string(),
                            tool_name: "deploy".to_string(),
                            arguments: json!({"token": "SECRET_PENDING_APPROVAL"}),
                            reason: Some("SECRET_PENDING_REASON".to_string()),
                            annotations: Default::default(),
                        },
                    )
                    .with_argument_digest(digest1.clone()),
                },
            )
            .unwrap();

        let target_id = if target_kind == "intent" {
            intent1.id.clone()
        } else {
            susp1.id.clone()
        };
        store
            .erase_entries(
                id,
                None,
                EntryErasureRequest::new("purge direct operation record")
                    .with_entry_ids(vec![target_id]),
            )
            .unwrap();

        let raw_jsonl = fs::read_to_string(store.session_path(id)).unwrap();
        for secret in [
            "SECRET_ATTEMPT1_ARGS",
            "SECRET_ATTEMPT2_ARGS",
            "SECRET_SUSP1_REASON",
            "SECRET_SUSP1_CP",
            "SECRET_OUTCOME_SUSP_PROMPT",
            "SECRET_OUTCOME_CP",
            "SECRET_SUSP2_REASON",
            "SECRET_SUSP2_CP",
            "SECRET_PENDING_APPROVAL",
            "SECRET_PENDING_REASON",
            digest1.as_str(),
            digest2.as_str(),
        ] {
            assert!(
                !raw_jsonl.contains(secret),
                "target={target_kind}: secret `{secret}` leaked in JSONL"
            );
        }
    }
}

#[test]
fn pending_interactions_does_not_resurface_prior_attempt_or_digest_mismatched_args() {
    let dir = TempDirGuard::new("loom-session-pending-intent-isolation");
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = &created.id;

    let exec = ExecutionRef::new(id, "runtime", "inv-1").for_operation("op-1");
    let raw_args = json!({"secret": "RAW_TOOL_CALL_ARG"});
    let attempt1_args = json!({"secret": "ATTEMPT1_EFFECTIVE_ARG"});
    let attempt1_digest = loom_core::canonical_arguments_digest(&attempt1_args);
    let expected_digest = loom_core::canonical_arguments_digest(&json!({"n": 5}));

    store
        .append(
            id,
            EntryKind::Message {
                message: Message::assistant(vec![
                    ContentBlock::tool_call("call-1", "deploy", raw_args.clone()),
                    ContentBlock::tool_call("call-mismatch", "deploy", raw_args),
                ]),
            },
        )
        .unwrap();
    // Attempt 1 has args; attempt 2 has arguments = None (e.g. erased).
    store
        .append(
            id,
            EntryKind::OperationIntent {
                intent: OperationIntentRecord {
                    execution: exec.clone(),
                    tool_call_id: "call-1".to_string(),
                    tool_name: "deploy".to_string(),
                    source_ordinal: 0,
                    attempt: 1,
                    argument_digest: attempt1_digest.clone(),
                    arguments: Some(attempt1_args),
                    policy_fingerprint: None,
                    extension_generation: None,
                    replay_safety: ReplaySafety::NotReplaySafe,
                },
            },
        )
        .unwrap();
    store
        .append(
            id,
            EntryKind::OperationIntent {
                intent: OperationIntentRecord {
                    execution: exec.clone(),
                    tool_call_id: "call-1".to_string(),
                    tool_name: "deploy".to_string(),
                    source_ordinal: 0,
                    attempt: 2,
                    argument_digest: String::new(),
                    arguments: None,
                    policy_fingerprint: None,
                    extension_generation: None,
                    replay_safety: ReplaySafety::NotReplaySafe,
                },
            },
        )
        .unwrap();
    store
        .append(
            id,
            EntryKind::SuspensionRecord {
                execution: exec.clone(),
                request: SuspensionRequest::ConfirmationRequired {
                    interaction_id: "ix-attempt-2-erased".to_string(),
                    tool_call_id: "call-1".to_string(),
                    operation_id: "op-1".to_string(),
                    attempt: 2,
                    tool_name: "deploy".to_string(),
                    argument_digest: String::new(),
                    reason: "confirm".to_string(),
                    suggestions: vec![],
                    scope_options: vec![],
                    remaining_timeout_ms: None,
                    extension_id: None,
                    extension_generation: None,
                    checkpoint: None,
                },
            },
        )
        .unwrap();
    // No OperationIntent, but raw ToolCall args disagree with SuspensionRecord digest.
    store
        .append(
            id,
            EntryKind::SuspensionRecord {
                execution: ExecutionRef::new(id, "runtime", "inv-1").for_operation("op-mismatch"),
                request: SuspensionRequest::ConfirmationRequired {
                    interaction_id: "ix-digest-mismatch".to_string(),
                    tool_call_id: "call-mismatch".to_string(),
                    operation_id: "op-mismatch".to_string(),
                    attempt: 1,
                    tool_name: "deploy".to_string(),
                    argument_digest: expected_digest,
                    reason: "confirm".to_string(),
                    suggestions: vec![],
                    scope_options: vec![],
                    remaining_timeout_ms: None,
                    extension_id: None,
                    extension_generation: None,
                    checkpoint: None,
                },
            },
        )
        .unwrap();

    let loaded = store.load(id).unwrap();
    let pending = pending_interactions(&loaded).unwrap();
    assert_eq!(pending.len(), 2);
    for item in pending {
        match item.kind {
            InteractionKind::ToolApproval { arguments, .. } => {
                assert_eq!(
                    arguments,
                    json!({}),
                    "interaction `{}` must not resurface prior-attempt, raw, or digest-mismatched args",
                    item.id
                );
            }
            other => panic!("expected ToolApproval, got {other:?}"),
        }
    }
}

#[test]
fn pending_interactions_suppresses_raw_tool_call_args_after_suspension_erasure_without_intent() {
    let dir = TempDirGuard::new("loom-session-erased-susp-no-intent");
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = &created.id;

    let raw_args = json!({"token": "SECRET_RAW_CALL_ARGS"});
    let digest = loom_core::canonical_arguments_digest(&raw_args);
    let exec = ExecutionRef::new(id, "runtime", "inv-1").for_operation("op-1");

    store
        .append(
            id,
            EntryKind::Message {
                message: Message::assistant(vec![ContentBlock::tool_call(
                    "call-no-intent",
                    "deploy",
                    raw_args,
                )]),
            },
        )
        .unwrap();
    let susp_entry = store
        .append(
            id,
            EntryKind::SuspensionRecord {
                execution: exec,
                request: SuspensionRequest::ConfirmationRequired {
                    interaction_id: "ix-erased-no-intent".to_string(),
                    tool_call_id: "call-no-intent".to_string(),
                    operation_id: "op-1".to_string(),
                    attempt: 1,
                    tool_name: "deploy".to_string(),
                    argument_digest: digest,
                    reason: "confirm deploy".to_string(),
                    suggestions: vec![],
                    scope_options: vec![],
                    remaining_timeout_ms: None,
                    extension_id: None,
                    extension_generation: None,
                    checkpoint: None,
                },
            },
        )
        .unwrap();

    store
        .erase_entries(
            id,
            None,
            EntryErasureRequest::new("erase suspension record only")
                .with_entry_ids(vec![susp_entry.id]),
        )
        .unwrap();

    let loaded = store.load(id).unwrap();
    let pending = pending_interactions(&loaded).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].argument_digest, None);
    match &pending[0].kind {
        InteractionKind::ToolApproval { arguments, .. } => {
            assert_eq!(arguments, &json!({}));
        }
        other => panic!("expected ToolApproval, got {other:?}"),
    }
}

#[test]
fn legacy_v2_invocation_ended_without_error_deserializes_as_none() {
    let line = json!({
        "id": "e1",
        "parentId": null,
        "v": 2,
        "type": "invocation_ended",
        "execution": ExecutionRef::new("s1", "runtime", "inv-legacy"),
        "status": "error"
    })
    .to_string();
    let parsed = loom_session::parse_entry_line(&line).unwrap();
    match parsed {
        loom_session::ParsedLine::Entry(entry) => match entry.kind {
            EntryKind::InvocationEnded {
                execution,
                status,
                error,
            } => {
                assert_eq!(execution.invocation_id, "inv-legacy");
                assert_eq!(status, loom_session::InvocationEndStatus::Error);
                assert_eq!(error, None);
            }
            other => panic!("expected InvocationEnded, got {other:?}"),
        },
        other => panic!("expected Entry, got {other:?}"),
    }
}

#[test]
fn erasing_invocation_ended_or_same_invocation_message_scrubs_invocation_error() {
    let dir = TempDirGuard::new("loom-session-erasure-inv-error");
    let store = FileSessionStore::new(dir.path());
    let created = store.create().unwrap();
    let id = &created.id;

    let make_failure = |msg: &str| {
        loom_core::FailureRecord::from_error(
            &loom_core::LoomError::new(loom_core::ErrorKind::Upstream, msg),
            loom_core::FailureOrigin::Provider,
            loom_core::ErrorDisposition::AbortTurn,
            loom_core::SideEffectState::NotStarted,
            loom_core::ErrorVisibility::Both,
        )
    };

    // Invocation 1: erase a message in its span -> scrubs inv-1 error.
    let exec1 = ExecutionRef::new(id, "runtime", "inv-1");
    store
        .append(
            id,
            EntryKind::InvocationStarted {
                execution: exec1.clone(),
                parent_invocation_id: None,
                root_invocation_id: "inv-1".into(),
                trigger: loom_core::ExecutionTrigger::UserInput,
                client_request_id: None,
            },
        )
        .unwrap();
    let msg1 = store
        .append(
            id,
            EntryKind::Message {
                message: Message::user("SENSITIVE_PROMPT_1"),
            },
        )
        .unwrap();
    store
        .append(
            id,
            EntryKind::InvocationEnded {
                execution: exec1,
                status: loom_session::InvocationEndStatus::Error,
                error: Some(make_failure("SENSITIVE_ERR_1")),
            },
        )
        .unwrap();

    // Invocation 2: erase the InvocationEnded entry itself -> scrubs inv-2 error.
    let exec2 = ExecutionRef::new(id, "runtime", "inv-2");
    store
        .append(
            id,
            EntryKind::InvocationStarted {
                execution: exec2.clone(),
                parent_invocation_id: None,
                root_invocation_id: "inv-2".into(),
                trigger: loom_core::ExecutionTrigger::UserInput,
                client_request_id: None,
            },
        )
        .unwrap();
    let end2 = store
        .append(
            id,
            EntryKind::InvocationEnded {
                execution: exec2,
                status: loom_session::InvocationEndStatus::Error,
                error: Some(make_failure("SENSITIVE_ERR_2")),
            },
        )
        .unwrap();

    // Invocation 3: untouched -> keeps its error intact.
    let exec3 = ExecutionRef::new(id, "runtime", "inv-3");
    store
        .append(
            id,
            EntryKind::InvocationStarted {
                execution: exec3.clone(),
                parent_invocation_id: None,
                root_invocation_id: "inv-3".into(),
                trigger: loom_core::ExecutionTrigger::UserInput,
                client_request_id: None,
            },
        )
        .unwrap();
    store
        .append(
            id,
            EntryKind::Message {
                message: Message::user("SAFE_PROMPT_3"),
            },
        )
        .unwrap();
    store
        .append(
            id,
            EntryKind::InvocationEnded {
                execution: exec3,
                status: loom_session::InvocationEndStatus::Error,
                error: Some(make_failure("KEEP_ERR_3")),
            },
        )
        .unwrap();

    store
        .erase_entries(
            id,
            None,
            EntryErasureRequest::new("purge sensitive invocations")
                .with_entry_ids(vec![msg1.id, end2.id]),
        )
        .unwrap();

    let loaded = store.load(id).unwrap();
    let ended_errors: Vec<(String, Option<String>)> = loaded
        .entries
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::InvocationEnded {
                execution, error, ..
            } => Some((
                execution.invocation_id.clone(),
                error.as_ref().map(|r| r.message.clone()),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        ended_errors,
        vec![
            ("inv-1".to_string(), None),
            ("inv-2".to_string(), None),
            ("inv-3".to_string(), Some("KEEP_ERR_3".to_string())),
        ]
    );
}
