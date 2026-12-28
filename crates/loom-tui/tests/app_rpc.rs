mod app_support;

use app_support::*;
use loom_app_client::{
    ActiveTurn, AttachmentCommitResult, ClientError, CommandKind, CommandListResult,
    CommandOutputAction, CommandRunResult, ExtensionInfo, ExtensionListResult,
    ExtensionReloadResult, InteractionResolveResult, InteractionResolveStatus, ModelListResult,
    PromptContent, ServerCapabilities, SessionDeleteResult, SessionEvent, SessionEventParams,
    SessionForkResult, SessionListResult, SessionLoadResult, SessionPromptResult, SessionStatus,
    Snapshot, StreamingBehavior,
};
use loom_tui::{
    Activity, AttachmentChip, Composer, Effect, ForkChoice, Modal, OpenedSession, PickerMode,
    RpcOutcome, SessionTarget,
};

fn load_result(snapshot: Snapshot) -> SessionLoadResult {
    SessionLoadResult { snapshot }
}

fn opened_ok(state_id: &str, snapshot: Snapshot) -> RpcOutcome {
    RpcOutcome::Opened(Ok(OpenedSession {
        session_id: state_id.to_string(),
        snapshot: Box::new(snapshot),
        commands: vec![command("deploy", "Deploy the app", CommandKind::Extension)],
        command_diagnostics: Vec::new(),
        models: models(),
        capabilities: test_capabilities(),
    }))
}

fn event_for(session_id: &str, seq: u64, event: SessionEvent) -> SessionEventParams {
    SessionEventParams {
        session_id: session_id.to_string(),
        log_epoch: 1,
        seq,
        event_id: format!("evt-{seq}"),
        timestamp: 1_700_000_000_000 + seq,
        execution: None,
        frame: None,
        event,
    }
}

#[test]
fn opened_replaces_state_and_opens_pending_modals() {
    let mut state = new_state();
    state.composer.set_text("draft");
    state.attachments.push(AttachmentChip {
        attachment: attachment_ref(),
        name: "note.txt".to_string(),
    });
    state.modals.push(Modal::Info {
        title: "old".to_string(),
        body: "old".to_string(),
        scroll: 0,
    });
    state.running = true;
    state.activity = Activity::Compacting;

    let mut snap = snapshot();
    snap.session_id = "session-9".to_string();
    snap.log_epoch = 2;
    snap.seq = 5;
    snap.status = SessionStatus::Running;
    snap.active_turn = Some(turn(1));
    snap.info.model = Some("new-model".to_string());
    snap.messages = vec![entry("u1", user_message("new transcript"))];
    snap.pending_interactions = vec![approval("int-new")];

    let effects = state.apply_rpc(opened_ok("session-9", snap));
    assert!(effects.is_empty());
    assert_eq!(state.session_id, "session-9");
    assert_eq!(state.workspace.as_deref(), Some("/work"));
    assert_eq!(state.info.model.as_deref(), Some("new-model"));
    assert!(render(&mut state).contains("new transcript"));
    assert!(state.running);
    assert_eq!(state.activity, Activity::Working);
    assert_eq!(state.active_turn.as_ref().map(|t| t.index), Some(1));
    assert_eq!(state.modals.len(), 1);
    assert!(state.modals.has_interaction("int-new"));
    assert!(state.composer.is_empty());
    assert!(state.attachments.is_empty());
    assert_eq!(state.models.len(), 3);
    assert!(state.commands.iter().any(|c| c.name == "deploy"));

    // Cursor is seeded from the new snapshot.
    let mut stale_event = event_for(
        "session-9",
        5,
        SessionEvent::AgentEnd {
            reason: loom_app_client::AgentEndReason::Completed,
        },
    );
    stale_event.log_epoch = 2;
    let stale = state.handle_session_event(&stale_event);
    assert!(stale.is_empty());
    assert!(state.running);
    let mut fresh_event = event_for(
        "session-9",
        6,
        SessionEvent::AgentEnd {
            reason: loom_app_client::AgentEndReason::Completed,
        },
    );
    fresh_event.log_epoch = 2;
    let fresh = state.handle_session_event(&fresh_event);
    assert_eq!(fresh, vec![Effect::RefreshSnapshot]);
    assert!(!state.running);
}

#[test]
fn opened_idle_snapshot_sets_idle_activity() {
    let mut state = new_state();
    state.running = true;
    state.activity = Activity::Working;
    let mut snap = snapshot();
    snap.status = SessionStatus::Idle;
    let outcome = opened_ok(SESSION, snap);
    state.apply_rpc(outcome);
    assert!(!state.running);
    assert_eq!(state.activity, Activity::Idle);
    assert!(state.active_turn.is_none());
}

#[test]
fn opened_error_is_reported() {
    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Opened(Err(rpc_error())));
    assert!(
        render(&mut state).contains("open session: rpc error (-32000): boom"),
        "{}",
        render(&mut state)
    );
    assert!(state.status_hint.is_none());

    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Opened(Err(ClientError::Disconnected)));
    assert!(render(&mut state).contains("open session: disconnected"));
    assert_eq!(
        state.persistent_alert.as_deref(),
        Some("open session: disconnected")
    );
}

#[test]
fn opened_resets_cursor_and_forks_choices() {
    let mut state = new_state();
    let mut snap = snapshot();
    snap.session_id = "session-x".to_string();
    snap.seq = 20;
    snap.messages = vec![entry("u1", user_message("hello fresh"))];
    state.apply_rpc(opened_ok("session-x", snap));
    assert_eq!(state.fork_choices.len(), 1);
    assert_eq!(state.fork_choices[0].entry_id.as_deref(), Some("u1"));
    assert_eq!(state.fork_choices[0].label, "hello fresh");

    // Old session events no longer match.
    let effects = state.handle_session_event(&event(21, SessionEvent::AgentStart));
    assert!(effects.is_empty());
    assert!(!state.running);
}

#[test]
fn reloaded_replaces_transcript_metadata_and_reopens_pending() {
    let mut state = state_with(&snapshot_with(vec![entry("old", user_message("old text"))]));
    state.composer.set_text("keep draft");
    state.modals.push(Modal::Info {
        title: "stale".to_string(),
        body: "stale".to_string(),
        scroll: 0,
    });

    let mut snap = snapshot();
    snap.seq = 30;
    snap.status = SessionStatus::Running;
    snap.active_turn = Some(turn(2));
    snap.info.model = Some("reloaded-model".to_string());
    snap.messages = vec![entry("new", user_message("reloaded text"))];
    snap.pending_interactions = vec![approval("int-r")];

    let effects = state.apply_rpc(RpcOutcome::Reloaded(Ok(load_result(snap))));
    assert_eq!(effects, vec![Effect::RefreshCommands, Effect::LoadModels]);
    let text = render(&mut state);
    assert!(text.contains("reloaded text"), "{text}");
    assert!(!text.contains("old text"), "{text}");
    assert_eq!(state.info.model.as_deref(), Some("reloaded-model"));
    assert!(state.running);
    assert_eq!(state.activity, Activity::Working);
    assert_eq!(state.active_turn.as_ref().map(|t| t.index), Some(2));
    assert_eq!(state.modals.len(), 1);
    assert!(state.modals.has_interaction("int-r"));
    assert_eq!(state.fork_choices.len(), 1);
    assert_eq!(state.fork_choices[0].entry_id.as_deref(), Some("new"));

    let effects = state.handle_session_event(&event(30, SessionEvent::AgentStart));
    assert!(effects.is_empty());
    let effects = state.handle_session_event(&event(31, SessionEvent::AgentStart));
    assert!(effects.is_empty());
    assert!(state.running);
}

#[test]
fn reloaded_error_is_reported() {
    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Reloaded(Err(transport_error())));
    assert!(render(&mut state).contains("reload session: transport error: closed"));
}

#[test]
fn refreshed_keeps_transcript_and_updates_metadata() {
    let mut state = state_with(&snapshot_with(vec![entry("old", user_message("keep me"))]));
    let mut snap = snapshot();
    snap.info.model = Some("fresh-model".to_string());
    snap.info.context = Some(loom_app_client::ContextUsage {
        prompt_tokens: 900,
        context_window: 4000,
        ..Default::default()
    });
    snap.usage = None;
    snap.messages = vec![entry("new", user_message("not shown"))];
    snap.pending_interactions = vec![approval("int-unused")];

    let effects = state.apply_rpc(RpcOutcome::Refreshed(Ok(load_result(snap))));
    assert!(effects.is_empty());
    let text = render(&mut state);
    assert!(text.contains("keep me"), "{text}");
    assert!(!text.contains("not shown"), "{text}");
    assert_eq!(state.info.model.as_deref(), Some("fresh-model"));
    assert!(state.usage.is_none());
    assert_eq!(state.context.as_ref().map(|c| c.prompt_tokens), Some(900));
    assert!(state.modals.is_empty());
    assert_eq!(state.fork_choices.len(), 1);
    assert_eq!(state.fork_choices[0].label, "not shown");
}

#[test]
fn refreshed_error_is_reported() {
    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Refreshed(Err(rpc_error())));
    assert!(render(&mut state).contains("refresh snapshot: rpc error (-32000): boom"));
}

#[test]
fn stale_reload_and_refresh_for_another_session_are_ignored() {
    let mut state = new_state();
    let mut other = snapshot_with(vec![entry("u1", user_message("other session"))]);
    other.session_id = "session-2".to_string();
    other.info.model = Some("other-model".to_string());
    other.info.context = None;

    state.apply_rpc(RpcOutcome::Refreshed(Ok(load_result(other.clone()))));
    assert_eq!(state.info.model.as_deref(), Some("claude-sonnet"));
    assert_eq!(state.context.as_ref().map(|c| c.prompt_tokens), Some(100));

    let effects = state.apply_rpc(RpcOutcome::Reloaded(Ok(load_result(other))));
    assert!(effects.is_empty());
    assert_eq!(state.session_id, SESSION);
    assert!(!render(&mut state).contains("other session"));
}

#[test]
fn prompt_ok_is_silent_and_error_is_reported() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Prompt {
        prompt_id: 1,
        result: Ok(SessionPromptResult {
            turn_id: Some("turn-1".to_string()),
            queued: false,
        }),
    });
    assert!(effects.is_empty());
    assert!(state.status_hint.is_none());
    assert!(!render(&mut state).contains("prompt"));

    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Prompt {
        prompt_id: 1,
        result: Err(rpc_error()),
    });
    assert!(render(&mut state).contains("prompt: rpc error (-32000): boom"));
}

#[test]
fn sessions_result_fills_open_picker() {
    let mut state = new_state();
    run_slash(&mut state, "/sessions");
    if let Some(Modal::SessionPicker { selected, .. }) = state.modals.top_mut() {
        *selected = 2;
    }
    let entries = vec![
        session_entry("session-2", Some("Second")),
        session_entry("session-3", None),
    ];
    let effects = state.apply_rpc(RpcOutcome::Sessions(Ok(SessionListResult {
        sessions: entries,
    })));
    assert!(effects.is_empty());
    match state.modals.top() {
        Some(Modal::SessionPicker {
            entries, selected, ..
        }) => {
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].session_id, "session-2");
            assert_eq!(*selected, 0);
        }
        other => panic!("expected session picker, got {other:?}"),
    }

    // With no picker open the result is ignored without error.
    let mut state = new_state();
    assert!(
        state
            .apply_rpc(RpcOutcome::Sessions(Ok(SessionListResult {
                sessions: Vec::new()
            })))
            .is_empty()
    );
    assert!(state.modals.is_empty());
}

#[test]
fn sessions_error_is_reported() {
    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Sessions(Err(rpc_error())));
    assert!(render(&mut state).contains("list sessions: rpc error (-32000): boom"));
}

#[test]
fn models_result_updates_state_and_open_picker_preserving_selection() {
    let mut state = new_state();
    state.modals.push(Modal::ModelPicker {
        models: vec![model("a", "p1"), model("b", "p2")],
        selected: 1,
        filter: Composer::new(),
        current: Some("a".to_string()),
        current_provider: Some("p1".to_string()),
    });
    let fresh = vec![model("c", "p3"), model("b", "p2")];
    let effects = state.apply_rpc(RpcOutcome::Models(Ok(ModelListResult {
        models: fresh.clone(),
    })));
    assert!(effects.is_empty());
    assert_eq!(state.models, fresh);
    match state.modals.top() {
        Some(Modal::ModelPicker {
            models,
            selected,
            filter,
            ..
        }) => {
            assert_eq!(models.len(), 2);
            assert_eq!(models[0].id, "c");
            assert_eq!(*selected, 1);
            assert!(filter.is_empty());
        }
        other => panic!("expected model picker, got {other:?}"),
    }
}

#[test]
fn models_result_falls_back_when_selected_model_disappears() {
    let mut state = new_state();
    state.modals.push(Modal::ModelPicker {
        models: vec![model("a", "p1"), model("b", "p2")],
        selected: 1,
        filter: Composer::new(),
        current: Some("a".to_string()),
        current_provider: Some("p1".to_string()),
    });
    let fresh = vec![model("a", "p1"), model("c", "p3")];
    state.apply_rpc(RpcOutcome::Models(Ok(ModelListResult { models: fresh })));
    match state.modals.top() {
        Some(Modal::ModelPicker { selected, .. }) => assert_eq!(*selected, 0),
        other => panic!("expected model picker, got {other:?}"),
    }
}

#[test]
fn models_error_is_reported() {
    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Models(Err(rpc_error())));
    assert!(render(&mut state).contains("list models: rpc error (-32000): boom"));
}

#[test]
fn mutation_outcome_reports_only_errors() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Mutation {
        label: "set model",
        result: Ok(()),
    });
    assert!(effects.is_empty());
    assert!(!render(&mut state).contains("set model"));

    let effects = state.apply_rpc(RpcOutcome::Mutation {
        label: "rename",
        result: Err(rpc_error()),
    });
    assert!(effects.is_empty());
    assert!(render(&mut state).contains("rename: rpc error (-32000): boom"));

    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Mutation {
        label: "compact",
        result: Err(ClientError::Disconnected),
    });
    assert_eq!(
        state.persistent_alert.as_deref(),
        Some("compact: disconnected")
    );
}

#[test]
fn fork_ok_removes_fork_picker_and_reloads() {
    let mut state = new_state();
    state.modals.push(Modal::Info {
        title: "Info".to_string(),
        body: "body".to_string(),
        scroll: 0,
    });
    state.modals.push(Modal::ForkPicker {
        choices: vec![ForkChoice {
            entry_id: None,
            label: "current leaf".to_string(),
        }],
        selected: 0,
    });
    state.modals.push(Modal::TreePicker {
        tree: None,
        selected: 0,
        collapsed: Default::default(),
        error: None,
    });
    let effects = state.apply_rpc(RpcOutcome::Fork(Ok(SessionForkResult {
        session_id: "forked".to_string(),
        leaf: None,
    })));
    assert_eq!(effects, vec![Effect::ReloadTranscript]);
    assert_eq!(state.modals.len(), 1);
    assert!(matches!(state.modals.top(), Some(Modal::Info { .. })));
    assert!(
        state
            .modals
            .iter()
            .all(|m| !matches!(m, Modal::ForkPicker { .. } | Modal::TreePicker { .. }))
    );
}

#[test]
fn fork_error_is_reported() {
    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Fork(Err(rpc_error())));
    assert!(render(&mut state).contains("fork: rpc error (-32000): boom"));
}

#[allow(clippy::result_large_err)]
fn delete_result(session_id: &str) -> Result<SessionDeleteResult, ClientError> {
    Ok(SessionDeleteResult {
        session_id: session_id.to_string(),
        deleted: true,
    })
}

#[test]
fn deleting_current_session_opens_new_session() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Deleted {
        session_id: SESSION.to_string(),
        result: delete_result(SESSION),
    });
    assert_eq!(
        effects,
        vec![Effect::OpenSession {
            target: SessionTarget::New { model: None }
        }]
    );
}

#[test]
fn deleting_other_session_refreshes_open_picker_or_does_nothing() {
    let mut state = new_state();
    state.modals.push(Modal::SessionPicker {
        entries: vec![session_entry("other", Some("Other"))],
        filter: Composer::new(),
        selected: 0,
        mode: PickerMode::Browse,
        current_session: Some(SESSION.to_string()),
    });
    let effects = state.apply_rpc(RpcOutcome::Deleted {
        session_id: "other".to_string(),
        result: delete_result("other"),
    });
    assert_eq!(effects, vec![Effect::LoadSessions]);

    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Deleted {
        session_id: "other".to_string(),
        result: delete_result("other"),
    });
    assert!(effects.is_empty());
}

#[test]
fn deleting_error_is_reported() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Deleted {
        session_id: "other".to_string(),
        result: Err(rpc_error()),
    });
    assert!(effects.is_empty());
    assert!(render(&mut state).contains("delete session: rpc error (-32000): boom"));
}

#[allow(clippy::result_large_err)]
fn resolved_ok(id: &str) -> Result<InteractionResolveResult, ClientError> {
    Ok(InteractionResolveResult {
        interaction_id: id.to_string(),
        status: InteractionResolveStatus::Resolved,
    })
}

#[test]
fn resolved_ok_is_noop() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Resolved {
        interaction_id: "int-1".to_string(),
        result: resolved_ok("int-1"),
    });
    assert!(effects.is_empty());
    assert!(!render(&mut state).contains("resolve interaction"));
}

#[test]
fn resolved_error_reopens_pending_interaction_modal() {
    let mut snap = snapshot();
    snap.pending_interactions = vec![approval("int-1")];
    let mut state = state_with(&snap);
    assert!(state.modals.has_interaction("int-1"));
    state.modals.clear();

    let effects = state.apply_rpc(RpcOutcome::Resolved {
        interaction_id: "int-1".to_string(),
        result: Err(rpc_error()),
    });
    assert!(effects.is_empty());
    assert!(render(&mut state).contains("resolve interaction: rpc error (-32000): boom"));
    assert!(state.modals.has_interaction("int-1"));

    // A stale resolution for an interaction no longer pending stays closed.
    let mut state = state_with(&snap);
    state.modals.clear();
    state.pending.remove("int-1");
    state.apply_rpc(RpcOutcome::Resolved {
        interaction_id: "int-1".to_string(),
        result: Err(rpc_error()),
    });
    assert!(state.modals.is_empty());
}

#[test]
fn command_run_success_pushes_notice_or_fallback() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "deploy".to_string(),
        result: Ok(CommandRunResult::display("deployed ok")),
    });
    assert_eq!(
        effects,
        vec![
            Effect::RefreshSnapshot,
            Effect::RefreshCommands,
            Effect::LoadModels,
        ]
    );
    assert!(render(&mut state).contains("deployed ok"));

    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "deploy".to_string(),
        result: Ok(CommandRunResult::display("")),
    });
    assert_eq!(
        effects,
        vec![
            Effect::RefreshSnapshot,
            Effect::RefreshCommands,
            Effect::LoadModels,
        ]
    );
    assert!(render(&mut state).contains("command completed"));

    // Without advertised command/list, only the snapshot refresh is emitted.
    let mut no_cmd_list = new_state();
    no_cmd_list.set_capabilities(ServerCapabilities::default());
    let effects = no_cmd_list.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "deploy".to_string(),
        result: Ok(CommandRunResult::display("ok")),
    });
    assert_eq!(effects, vec![Effect::RefreshSnapshot]);
}

#[test]
fn command_run_error_is_reported_with_slash_name() {
    let mut state = new_state();
    state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "deploy".to_string(),
        result: Err(rpc_error()),
    });
    assert!(render(&mut state).contains("/deploy: rpc error (-32000): boom"));
}

#[test]
fn command_run_output_action_drives_submit_to_model_vs_display() {
    // Even without cached command descriptors, `CommandRunResult.output_action`
    // directly drives SubmitToModel vs Display.
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "review".to_string(),
        result: Ok(CommandRunResult {
            output: "Please review the latest diff".to_string(),
            command: Some(command("review", "Review the change", CommandKind::Skill)),
            output_action: CommandOutputAction::SubmitToModel,
        }),
    });
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text {
            text: "Please review the latest diff".to_string()
        }]
    ));

    // Empty/whitespace SubmitToModel output is skipped rather than submitted.
    let empty_submit = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "review".to_string(),
        result: Ok(CommandRunResult {
            output: "   \n ".to_string(),
            command: None,
            output_action: CommandOutputAction::SubmitToModel,
        }),
    });
    assert!(empty_submit.is_empty());

    state.running = true;
    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "brief".to_string(),
        result: Ok(CommandRunResult {
            output: "Summarize today's changes".to_string(),
            command: Some(command("brief", "Write a brief", CommandKind::Template)),
            output_action: CommandOutputAction::SubmitToModel,
        }),
    });
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::Steer,
            ..
        }] if content == &[PromptContent::Text {
            text: "Summarize today's changes".to_string()
        }]
    ));

    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "deploy".to_string(),
        result: Ok(CommandRunResult {
            output: "deployed ok".to_string(),
            command: Some(command("deploy", "Deploy the app", CommandKind::Extension)),
            output_action: CommandOutputAction::Display,
        }),
    });
    assert_eq!(
        effects,
        vec![
            Effect::RefreshSnapshot,
            Effect::RefreshCommands,
            Effect::LoadModels,
        ]
    );
    assert!(render(&mut state).contains("deployed ok"));
}

#[test]
fn hidden_submit_to_model_command_submits_output_to_model() {
    let mut state = new_state();
    let mut hidden_prompt = command("secret", "Hidden prompt command", CommandKind::Extension);
    hidden_prompt.output_action = CommandOutputAction::SubmitToModel;
    hidden_prompt.hidden = true;
    state.set_commands(vec![hidden_prompt.clone()]);

    assert!(
        !state.commands.iter().any(|cmd| cmd.name == "secret"),
        "hidden command must stay out of visible commands"
    );

    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "SECRET".to_string(),
        result: Ok(CommandRunResult {
            output: "Generated prompt body".to_string(),
            command: Some(hidden_prompt),
            output_action: CommandOutputAction::SubmitToModel,
        }),
    });
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text {
            text: "Generated prompt body".to_string(),
        }]
    ));
    assert!(!render(&mut state).contains("Generated prompt body"));
}

#[test]
fn command_run_result_from_previous_session_is_not_applied_after_switch() {
    // The command was queued on SESSION while an OpenSession to session-b was
    // in flight; the switch completes before the command result arrives.
    let mut state = new_state();
    let mut snap = snapshot();
    snap.session_id = "session-b".to_string();
    state.apply_rpc(opened_ok("session-b", snap));
    assert_eq!(state.session_id, "session-b");

    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "review".to_string(),
        result: Ok(CommandRunResult {
            output: "Please review the latest diff".to_string(),
            command: None,
            output_action: CommandOutputAction::SubmitToModel,
        }),
    });
    assert!(
        effects.is_empty(),
        "a stale submit-to-model result must never prompt another session: {effects:?}"
    );

    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "deploy".to_string(),
        result: Ok(CommandRunResult::display("deployed ok")),
    });
    assert!(effects.is_empty(), "{effects:?}");
    state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "deploy".to_string(),
        result: Err(rpc_error()),
    });
    let rendered = render(&mut state);
    assert!(!rendered.contains("deployed ok"), "{rendered}");
    assert!(!rendered.contains("/deploy: rpc error"), "{rendered}");
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|hint| hint.contains("/deploy")),
        "{:?}",
        state.status_hint
    );
}

#[test]
fn commands_changed_event_triggers_refresh_commands_without_advancing_cursor() {
    let mut state = new_state();
    let before_seq = state.cursor().unwrap().seq;
    let effects = state.handle_session_event(&event(before_seq, SessionEvent::CommandsChanged));
    assert_eq!(effects, vec![Effect::RefreshCommands]);
    assert_eq!(state.cursor().unwrap().seq, before_seq);

    // Without advertised `command/list`, CommandsChanged does not emit RefreshCommands.
    let mut unsupported = new_state();
    unsupported.set_capabilities(ServerCapabilities::default());
    let effects =
        unsupported.handle_session_event(&event(before_seq, SessionEvent::CommandsChanged));
    assert!(effects.is_empty());
}

#[test]
fn extensions_reloaded_emits_refresh_commands_and_updates_commands() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::ExtensionsReloaded(Ok(ExtensionReloadResult {
        reloaded: false,
        diagnostics: Vec::new(),
    })));
    assert!(effects.is_empty());
    assert!(render(&mut state).contains("extensions unchanged"));

    let effects = state.apply_rpc(RpcOutcome::ExtensionsReloaded(Ok(ExtensionReloadResult {
        reloaded: true,
        diagnostics: Vec::new(),
    })));
    assert_eq!(effects, vec![Effect::RefreshCommands, Effect::LoadModels]);
    assert!(render(&mut state).contains("extensions reloaded"));

    // Stale command list for another session is ignored.
    let effects = state.apply_rpc(RpcOutcome::Commands {
        session_id: "other-session".to_string(),
        result: Ok(CommandListResult {
            commands: vec![command("stale", "Stale command", CommandKind::Extension)],
            diagnostics: Vec::new(),
        }),
    });
    assert!(effects.is_empty());
    assert!(!state.commands.iter().any(|cmd| cmd.name == "stale"));

    // Matching session updates merged commands and palette registry.
    let effects = state.apply_rpc(RpcOutcome::Commands {
        session_id: state.session_id.clone(),
        result: Ok(CommandListResult {
            commands: vec![command("fresh", "Fresh command", CommandKind::Extension)],
            diagnostics: Vec::new(),
        }),
    });
    assert!(effects.is_empty());
    assert!(state.commands.iter().any(|cmd| cmd.name == "fresh"));
    assert!(
        state
            .palette
            .commands()
            .iter()
            .any(|cmd| cmd.name == "fresh")
    );
    assert!(!state.commands.iter().any(|cmd| cmd.name == "model"));

    // Without advertised command/list, reload skips command refresh.
    let mut no_cmd_list = new_state();
    no_cmd_list.set_capabilities(ServerCapabilities::default());
    let effects =
        no_cmd_list.apply_rpc(RpcOutcome::ExtensionsReloaded(Ok(ExtensionReloadResult {
            reloaded: true,
            diagnostics: Vec::new(),
        })));
    assert!(effects.is_empty());
}

#[test]
fn extensions_outcomes_open_info_or_notice() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Extensions(Ok(ExtensionListResult {
        generation: 3,
        extensions: vec![ExtensionInfo {
            name: "lint".to_string(),
            version: "1.2.0".to_string(),
            source: Some("local".to_string()),
            api_version: Some("1".to_string()),
            capabilities: vec!["commands".to_string()],
            errors: vec!["missing hook".to_string()],
        }],
    })));
    assert!(effects.is_empty());
    match state.modals.top() {
        Some(Modal::Info { title, body, .. }) => {
            assert_eq!(title, "Extensions");
            assert!(body.contains("generation: 3"));
            assert!(body.contains("lint 1.2.0 (api v1) — local"));
            assert!(body.contains("capabilities: commands"));
            assert!(body.contains("error: missing hook"));
        }
        other => panic!("expected extensions info modal, got {other:?}"),
    }

    let mut state = new_state();
    state.apply_rpc(RpcOutcome::ExtensionsReloaded(Ok(ExtensionReloadResult {
        reloaded: true,
        diagnostics: Vec::new(),
    })));
    assert!(render(&mut state).contains("extensions reloaded"));

    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Extensions(Err(rpc_error())));
    assert!(render(&mut state).contains("list extensions: rpc error (-32000): boom"));
}

#[test]
fn rename_success_refreshes_open_session_picker() {
    let mut state = new_state();
    state.modals.push(Modal::SessionPicker {
        entries: Vec::new(),
        filter: Composer::new(),
        selected: 0,
        mode: PickerMode::Browse,
        current_session: Some(state.session_id.clone()),
    });
    let effects = state.apply_rpc(RpcOutcome::Mutation {
        label: "rename",
        result: Ok(()),
    });
    assert_eq!(effects, vec![Effect::LoadSessions]);

    // Without an open picker, a rename mutation stays quiet.
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Mutation {
        label: "rename",
        result: Ok(()),
    });
    assert!(effects.is_empty());
}

#[test]
fn attachment_success_adds_chip_and_error_is_reported() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Attachment {
        name: "note.txt".to_string(),
        result: Ok(AttachmentCommitResult {
            attachment_ref: attachment_ref(),
        }),
    });
    assert!(effects.is_empty());
    assert_eq!(state.attachments.len(), 1);
    assert_eq!(state.attachments[0].name, "note.txt");
    assert_eq!(state.attachments[0].attachment, attachment_ref());

    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Attachment {
        name: "note.txt".to_string(),
        result: Err(transport_error()),
    });
    assert!(state.attachments.is_empty());
    assert!(render(&mut state).contains("attach note.txt: transport error: closed"));
}

#[test]
fn generic_error_outcome_reports_and_sets_hint_only_when_disconnected() {
    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Error {
        context: "upload",
        error: transport_error(),
    });
    assert!(render(&mut state).contains("upload: transport error: closed"));
    assert!(state.status_hint.is_none());

    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Error {
        context: "upload",
        error: ClientError::Disconnected,
    });
    assert_eq!(
        state.persistent_alert.as_deref(),
        Some("upload: disconnected")
    );
}

#[test]
fn client_error_converts_to_generic_outcome() {
    let outcome = RpcOutcome::from(rpc_error());
    assert_eq!(
        outcome,
        RpcOutcome::Error {
            context: "client error",
            error: rpc_error(),
        }
    );
    let mut state = new_state();
    state.apply_rpc(outcome);
    assert!(render(&mut state).contains("client error: rpc error (-32000): boom"));
}

#[test]
fn activity_busy_predicate() {
    assert!(!Activity::Idle.is_busy());
    assert!(Activity::Working.is_busy());
    assert!(Activity::Compacting.is_busy());
    assert!(
        Activity::Retrying {
            attempt: 1,
            delay_ms: 10,
            started_at: std::time::Instant::now(),
            status_code: None,
        }
        .is_busy()
    );
}

#[test]
fn fork_choices_filter_and_format_user_messages() {
    let mut snap = snapshot();
    snap.messages = vec![
        entry("u1", user_message("first line\nsecond line")),
        loom_app_client::SnapshotMessage {
            entry_id: None,
            message: user_message("no entry id"),
        },
        entry("a1", assistant_message("assistant text")),
        entry("u2", user_message("")),
        entry("u3", user_message(&"x".repeat(100))),
    ];
    let state = state_with(&snap);
    let choices: Vec<(&Option<String>, String)> = state
        .fork_choices
        .iter()
        .map(|choice| (&choice.entry_id, choice.label.clone()))
        .collect();
    assert_eq!(choices.len(), 3);
    assert_eq!(choices[0].0.as_deref(), Some("u1"));
    assert_eq!(choices[0].1, "first line second line");
    assert_eq!(choices[1].0.as_deref(), Some("u2"));
    assert_eq!(choices[1].1, "(no text)");
    assert_eq!(choices[2].0.as_deref(), Some("u3"));
    assert_eq!(loom_tui::display_width(&choices[2].1), 60);
    assert!(choices[2].1.ends_with('…'));
}

#[test]
fn opened_error_leaves_cursor_intact() {
    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Opened(Err(rpc_error())));
    let effects = state.handle_session_event(&event(11, SessionEvent::AgentStart));
    assert!(effects.is_empty());
    assert!(state.running);
}

#[test]
fn resolved_error_for_unknown_interaction_does_not_open_modal() {
    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Resolved {
        interaction_id: "missing".to_string(),
        result: Err(rpc_error()),
    });
    assert!(state.modals.is_empty());
    assert!(render(&mut state).contains("resolve interaction"));
}

#[test]
fn opened_result_active_turn_from_snapshot_is_carried() {
    let mut state = new_state();
    let mut snap = snapshot();
    snap.status = SessionStatus::Running;
    snap.active_turn = Some(ActiveTurn {
        turn_id: "turn-live".to_string(),
        index: 4,
    });
    state.apply_rpc(opened_ok(SESSION, snap));
    assert_eq!(
        state.active_turn.as_ref().map(|t| t.turn_id.as_str()),
        Some("turn-live")
    );
    assert!(state.activity.is_busy());
}

#[test]
fn extensions_reloaded_resync_reload_and_command_run_refresh_models() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::ExtensionsReloaded(Ok(ExtensionReloadResult {
        reloaded: true,
        diagnostics: Vec::new(),
    })));
    assert!(effects.contains(&Effect::RefreshCommands));
    assert!(effects.contains(&Effect::LoadModels));

    let mut snap = snapshot();
    snap.seq = 20;
    let effects = state.apply_rpc(RpcOutcome::Resynced {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult {
            snapshot: snap.clone(),
        }),
    });
    assert!(effects.contains(&Effect::RefreshCommands));
    assert!(effects.contains(&Effect::LoadModels));

    let effects = state.apply_rpc(RpcOutcome::Reloaded(Ok(SessionLoadResult {
        snapshot: snap,
    })));
    assert!(effects.contains(&Effect::RefreshCommands));
    assert!(effects.contains(&Effect::LoadModels));

    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "reload".to_string(),
        result: Ok(CommandRunResult::display("ok")),
    });
    assert!(effects.contains(&Effect::RefreshSnapshot));
    assert!(effects.contains(&Effect::RefreshCommands));
    assert!(effects.contains(&Effect::LoadModels));

    let mut no_models = new_state();
    no_models.set_capabilities(ServerCapabilities::default());
    let effects = no_models.apply_rpc(RpcOutcome::ExtensionsReloaded(Ok(ExtensionReloadResult {
        reloaded: true,
        diagnostics: Vec::new(),
    })));
    assert!(!effects.contains(&Effect::LoadModels));
}
