//! Regression tests for quick-switch correlation, read-only guards,
//! task output refresh on selection replacement, and file-search/trigger
//! capability gating.

use crate::app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    BoardListResult, BoardPostDto, BoardReadResult, BoardSummary, CommandAction, CommandActionKind,
    CommandInfo, CommandKind, GrantScope, InteractionResolution, PermissionModeDescriptor,
    PermissionModeRisk, QueuedInputItem, ServerCapabilities, SessionEvent, SessionEventParams,
    SessionStatus, StreamingBehavior, TaskDescriptor, TaskListResult, TaskReadOutputResult,
    TriggerGroup, TriggerItem, TriggerKind, TriggerListResult, methods,
};
use loom_tui::app::{InspectorTab, Modal};
use loom_tui::{AppState, Effect, KeyStroke, RpcOutcome};

fn command_with_action(name: &str, kind: CommandActionKind) -> CommandInfo {
    let mut info = command(name, name, CommandKind::Builtin);
    info.action = Some(CommandAction::new(kind));
    info
}

fn quick_switch_state() -> AppState {
    let mut state = new_state();
    let mut caps = test_capabilities();
    caps.permission_modes = vec!["ask".to_string(), "edit".to_string()];
    caps.permission_mode_descriptors = vec![
        PermissionModeDescriptor {
            id: "ask".to_string(),
            label: Some("Ask".to_string()),
            risk: Some(PermissionModeRisk::Low),
            cycle_eligible: true,
            ..Default::default()
        },
        PermissionModeDescriptor {
            id: "edit".to_string(),
            label: Some("Edit".to_string()),
            risk: Some(PermissionModeRisk::Medium),
            cycle_eligible: true,
            ..Default::default()
        },
    ];
    state.set_capabilities(caps);
    state.info.permission_mode = Some("ask".to_string());
    state
}

fn correlated_approval(id: &str) -> loom_app_client::PendingInteraction {
    let mut interaction = approval(id);
    interaction.session_id = Some(SESSION.to_string());
    interaction.invocation_id = Some("inv-1".to_string());
    interaction.operation_id = Some("op-1".to_string());
    interaction.attempt = Some(1);
    interaction.argument_digest = Some("sha256:abc".to_string());
    interaction
}

fn task_desc(id: &str, label: &str, state: &str, interactive: bool) -> TaskDescriptor {
    TaskDescriptor {
        id: id.to_string(),
        kind: "shell".to_string(),
        label: label.to_string(),
        state: state.to_string(),
        exit_code: None,
        error: None,
        timeout_kind: None,
        started_at_ms: Some(100),
        ended_at_ms: None,
        duration_ms: None,
        interactive,
        artifact_ref: None,
    }
}

fn full_state_with_commands() -> AppState {
    let mut state = quick_switch_state();
    state.capabilities.tasks = true;
    state.set_commands(vec![
        command_with_action("board", CommandActionKind::InspectBoard),
        command_with_action("agents", CommandActionKind::InspectSubsessions),
        command_with_action("tasks", CommandActionKind::InspectSubsessions),
    ]);
    state
}

#[test]
fn unrelated_permission_mode_set_does_not_resolve_or_requeue_quick_switch() {
    let mut state = quick_switch_state();
    let interaction = correlated_approval("int-unrel");
    let _ =
        state.handle_session_event(&event(11, SessionEvent::InteractionPending { interaction }));

    let effects = press(&mut state, key(KeyCode::Char('g')));
    let qs_id = match effects.as_slice() {
        [
            Effect::SetPermissionMode {
                mode,
                quick_switch_id: Some(id),
            },
        ] if mode == "edit" => *id,
        other => panic!("expected quick-switch SetPermissionMode, got {other:?}"),
    };
    assert!(state.modals.is_empty());

    // Normal /mode Ok and wrong quick_switch_id Ok must not touch the stashed approval.
    assert!(
        state
            .apply_rpc(RpcOutcome::PermissionModeSet {
                session_id: SESSION.to_string(),
                quick_switch_id: None,
                result: Ok("ask".to_string()),
            })
            .is_empty()
    );
    assert!(
        state
            .apply_rpc(RpcOutcome::PermissionModeSet {
                session_id: SESSION.to_string(),
                quick_switch_id: Some(qs_id + 99),
                result: Ok("ask".to_string()),
            })
            .is_empty()
    );

    // Unrelated Err must not re-open the stashed approval modal.
    assert!(
        state
            .apply_rpc(RpcOutcome::PermissionModeSet {
                session_id: SESSION.to_string(),
                quick_switch_id: None,
                result: Err(rpc_error()),
            })
            .is_empty()
    );
    assert!(!state.modals.has_interaction("int-unrel"));

    // Matching quick_switch_id still resolves the stashed approval.
    let resolve_effects = state.apply_rpc(RpcOutcome::PermissionModeSet {
        session_id: SESSION.to_string(),
        quick_switch_id: Some(qs_id),
        result: Ok("edit".to_string()),
    });
    assert!(matches!(
        resolve_effects.as_slice(),
        [Effect::ResolveInteraction {
            interaction_id,
            resolution: InteractionResolution::Approved {
                grant_scope: Some(GrantScope::Once),
            },
            ..
        }] if interaction_id == "int-unrel"
    ));
}

#[test]
fn interaction_resolved_prunes_stashed_quick_switch_before_late_mode_commit() {
    let mut state = quick_switch_state();
    let interaction = correlated_approval("int-pruned");
    let _ =
        state.handle_session_event(&event(11, SessionEvent::InteractionPending { interaction }));

    let effects = press(&mut state, key(KeyCode::Char('g')));
    let qs_id = match effects.as_slice() {
        [
            Effect::SetPermissionMode {
                quick_switch_id: Some(id),
                ..
            },
        ] => *id,
        other => panic!("expected quick-switch SetPermissionMode, got {other:?}"),
    };

    // Interaction resolves externally before SetPermissionMode returns.
    let _ = state.handle_session_event(&event(
        12,
        SessionEvent::InteractionResolved {
            interaction_id: "int-pruned".to_string(),
            resolution: InteractionResolution::Denied { reason: None },
        },
    ));

    let late_effects = state.apply_rpc(RpcOutcome::PermissionModeSet {
        session_id: SESSION.to_string(),
        quick_switch_id: Some(qs_id),
        result: Ok("edit".to_string()),
    });
    assert!(
        late_effects.is_empty(),
        "late mode commit must not emit duplicate ResolveInteraction: {late_effects:?}"
    );
}

#[test]
fn child_interaction_resolved_prunes_stashed_quick_switch_before_late_mode_commit() {
    let mut state = quick_switch_state();
    let mut child_approval = correlated_approval("child-qs");
    child_approval.session_id = Some("child-1".to_string());
    child_approval.parent_session_id = Some(SESSION.to_string());
    assert!(state.handle_child_session_event(&SessionEventParams {
        session_id: "child-1".to_string(),
        log_epoch: 1,
        seq: 1,
        event_id: "ev-child-1".to_string(),
        timestamp: 0,
        execution: None,
        frame: None,
        event: SessionEvent::InteractionPending {
            interaction: child_approval,
        },
    }));

    let effects = press(&mut state, key(KeyCode::Char('g')));
    let qs_id = match effects.as_slice() {
        [
            Effect::SetPermissionMode {
                quick_switch_id: Some(id),
                ..
            },
        ] => *id,
        other => panic!("expected quick-switch SetPermissionMode, got {other:?}"),
    };

    assert!(state.handle_child_session_event(&SessionEventParams {
        session_id: "child-1".to_string(),
        log_epoch: 1,
        seq: 2,
        event_id: "ev-child-2".to_string(),
        timestamp: 0,
        execution: None,
        frame: None,
        event: SessionEvent::InteractionResolved {
            interaction_id: "child-qs".to_string(),
            resolution: InteractionResolution::Denied { reason: None },
        },
    }));

    let late_effects = state.apply_rpc(RpcOutcome::PermissionModeSet {
        session_id: SESSION.to_string(),
        quick_switch_id: Some(qs_id),
        result: Ok("edit".to_string()),
    });
    assert!(late_effects.is_empty());
}

#[test]
fn read_only_tab_blocks_cycle_mode_paste_image_and_dequeue() {
    let mut state = quick_switch_state();
    state.read_only = true;
    state.queued_inputs.push(QueuedInputItem {
        id: "q-1".to_string(),
        text: "queued draft".to_string(),
        behavior: StreamingBehavior::FollowUp,
        attachment_count: 0,
        attachments: Vec::new(),
        created_at_ms: 0,
    });

    // CyclePermissionMode (Shift+Tab)
    let cycle_effects = press(
        &mut state,
        KeyStroke::new(KeyCode::BackTab, KeyModifiers::NONE),
    );
    assert!(cycle_effects.is_empty());
    assert!(render(&mut state).contains("read-only"));

    // PasteClipboardImage (Ctrl+V)
    let paste_effects = press(
        &mut state,
        KeyStroke::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
    );
    assert!(paste_effects.is_empty());
    assert!(render(&mut state).contains("paste image disabled"));

    // DequeueLastInput (Alt+Up)
    let dequeue_effects = press(&mut state, KeyStroke::new(KeyCode::Up, KeyModifiers::ALT));
    assert!(dequeue_effects.is_empty());
    assert!(render(&mut state).contains("dequeue disabled"));
}

#[test]
fn read_only_tab_blocks_board_tasks_and_subsession_fork_modal_actions() {
    let mut state = full_state_with_commands();
    state.status = SessionStatus::Killed;
    state.read_only = true;
    state.tasks = vec![task_desc("task-1", "repl", "running", true)];

    // Board modal: p (post), r (reply), m (mark read) must emit no mutating effects.
    let _ = run_slash(&mut state, "/board");
    let modal_id = match state.modals.top() {
        Some(Modal::Board(board)) => board.modal_id,
        other => panic!("expected Modal::Board, got {other:?}"),
    };
    let _ = state.apply_rpc(RpcOutcome::BoardList {
        session_id: SESSION.to_string(),
        modal_id,
        request_id: 1,
        result: Ok(BoardListResult {
            boards: vec![BoardSummary {
                board_id: "b1".to_string(),
                scope_id: "scope-1".to_string(),
                title: "Board 1".to_string(),
                unread_count: 1,
                latest_seq: 1,
            }],
        }),
    });
    let _ = state.apply_rpc(RpcOutcome::BoardRead {
        session_id: SESSION.to_string(),
        modal_id,
        request_id: 1,
        result: Ok(BoardReadResult {
            board_id: "b1".to_string(),
            posts: vec![BoardPostDto {
                seq: 1,
                post_id: "p1".to_string(),
                board_id: "b1".to_string(),
                sender: "agent".to_string(),
                recipients: Vec::new(),
                body: "hello".to_string(),
                created_at_ms: 100,
                reply_to: None,
                mentions: Vec::new(),
            }],
            latest_seq: 1,
            unread_from_seq: Some(1),
            unread_count: 1,
            adjacency: Vec::new(),
        }),
    });

    // 'm' -> mark read blocked.
    let mark_effects = press(&mut state, key(KeyCode::Char('m')));
    assert!(mark_effects.is_empty());
    assert!(render(&mut state).contains("board mark read disabled"));

    // 'p' -> compose post + Enter blocked.
    let _ = press(&mut state, key(KeyCode::Char('p')));
    type_text(&mut state, "note");
    let post_effects = press(&mut state, key(KeyCode::Enter));
    assert!(post_effects.is_empty());
    assert!(render(&mut state).contains("board post disabled"));

    // 'r' -> compose reply + Enter blocked.
    let _ = press(&mut state, key(KeyCode::Char('r')));
    type_text(&mut state, "reply");
    let reply_effects = press(&mut state, key(KeyCode::Enter));
    assert!(reply_effects.is_empty());
    assert!(render(&mut state).contains("board post disabled"));
    let _ = press(&mut state, key(KeyCode::Esc));

    // Subsessions modal on killed root: fork_supported must be false and 'f' emits nothing.
    let _ = run_slash(&mut state, "/agents");
    match state.modals.top() {
        Some(Modal::Subsessions(modal)) => assert!(!modal.fork_supported),
        other => panic!("expected Modal::Subsessions, got {other:?}"),
    }
    let fork_effects = press(&mut state, key(KeyCode::Char('f')));
    assert!(fork_effects.is_empty());

    // Switch to Tasks tab: 'x' (stop) and 'i' (send input) emit no mutating effects.
    let _ = press(&mut state, key(KeyCode::Tab));
    assert!(matches!(
        state.modals.top(),
        Some(Modal::Subsessions(modal)) if modal.active_tab == InspectorTab::Tasks
    ));
    let stop_effects = press(&mut state, key(KeyCode::Char('x')));
    assert!(stop_effects.is_empty());
    assert!(render(&mut state).contains("stop task disabled"));

    let _ = press(&mut state, key(KeyCode::Char('i')));
    type_text(&mut state, "ls");
    let input_effects = press(&mut state, key(KeyCode::Enter));
    assert!(input_effects.is_empty());
    assert!(render(&mut state).contains("send task input disabled"));
}

#[test]
fn tasks_tab_list_replacing_selection_requests_new_output_and_ignores_stale_reply() {
    let mut state = full_state_with_commands();
    state.tasks = vec![task_desc("task-1", "first", "running", false)];
    let _ = run_slash(&mut state, "/agents");

    // Tab switch emits TaskList and initial TaskReadOutput("task-1").
    let effects = press(&mut state, key(KeyCode::Tab));
    assert!(effects.iter().any(|e| matches!(
        e,
        Effect::TaskReadOutput { task_id, .. } if task_id == "task-1"
    )));

    // Before task-1's output arrives, TaskList replaces [task-1] with [task-2].
    let follow_effects = state.apply_rpc(RpcOutcome::TaskList {
        session_id: SESSION.to_string(),
        result: Ok(TaskListResult {
            tasks: vec![task_desc("task-2", "second", "running", false)],
        }),
    });
    assert!(
        follow_effects.iter().any(|e| matches!(
            e,
            Effect::TaskReadOutput { task_id, .. } if task_id == "task-2"
        )),
        "expected TaskReadOutput for newly selected task-2, got {follow_effects:?}"
    );

    // Late output for task-1 must be ignored.
    let _ = state.apply_rpc(RpcOutcome::TaskOutput {
        session_id: SESSION.to_string(),
        task_id: "task-1".to_string(),
        result: Ok(TaskReadOutputResult {
            task_id: "task-1".to_string(),
            chunk: "stale output".to_string(),
            next_offset: 12,
            eof: true,
            truncated: false,
        }),
    });
    match state.modals.top() {
        Some(Modal::Subsessions(modal)) => {
            assert_eq!(modal.tasks.output_task_id.as_deref(), Some("task-2"));
            assert!(modal.tasks.output.is_empty());
            assert!(modal.tasks.output_loading);
        }
        other => panic!("expected Modal::Subsessions, got {other:?}"),
    }
}

#[test]
fn missing_files_search_cancel_suppresses_cancel_effects_on_esc_submit_and_modal() {
    let mut state = new_state();
    state.set_capabilities(ServerCapabilities {
        methods: vec![methods::FILES_SEARCH.to_string()],
        ..ServerCapabilities::default()
    });

    let start_in_flight = |s: &mut AppState, token: &str| {
        s.composer.set_text(token);
        let _ = s.sync_file_search();
        let mut emitted = Vec::new();
        for _ in 0..3 {
            emitted.extend(s.handle_tick());
        }
        assert!(
            emitted
                .iter()
                .any(|e| matches!(e, Effect::FileSearch { .. })),
            "expected FileSearch to start in flight for {token}: {emitted:?}"
        );
    };

    // Esc must emit zero FileSearchCancel.
    start_in_flight(&mut state, "@src1");
    let esc_effects = press(&mut state, key(KeyCode::Esc));
    assert!(
        !esc_effects
            .iter()
            .any(|e| matches!(e, Effect::FileSearchCancel { .. })),
        "unexpected cancel on Esc: {esc_effects:?}"
    );

    // Submit must emit zero FileSearchCancel.
    start_in_flight(&mut state, "@src2");
    let submit_effects = press(&mut state, key(KeyCode::Enter));
    assert!(
        !submit_effects
            .iter()
            .any(|e| matches!(e, Effect::FileSearchCancel { .. })),
        "unexpected cancel on submit: {submit_effects:?}"
    );

    // Opening a modal (Help via F1) must emit zero FileSearchCancel.
    start_in_flight(&mut state, "@src3");
    let modal_effects = press(&mut state, key(KeyCode::F(1)));
    assert!(
        !modal_effects
            .iter()
            .any(|e| matches!(e, Effect::FileSearchCancel { .. })),
        "unexpected cancel on modal open: {modal_effects:?}"
    );
}

#[test]
fn trigger_list_without_files_search_opens_mentions_without_emitting_file_search() {
    let mut state = new_state();
    state.set_capabilities(ServerCapabilities {
        methods: vec![methods::TRIGGER_LIST.to_string()],
        ..ServerCapabilities::default()
    });

    let mut effects = Vec::new();
    for ch in "@foo".chars() {
        effects.extend(press(&mut state, key(KeyCode::Char(ch))));
    }
    assert!(state.mention_popup_open());
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::LoadTriggers { query, .. } if query.as_deref() == Some("foo")
        )),
        "expected LoadTriggers effect, got {effects:?}"
    );
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::FileSearch { .. })),
        "must not emit FileSearch when FILES_SEARCH is unsupported: {effects:?}"
    );

    // Ticks must also never emit FileSearch or leave file_search loading stuck true.
    let mut tick_effects = Vec::new();
    for _ in 0..4 {
        tick_effects.extend(state.handle_tick());
    }
    assert!(
        !tick_effects
            .iter()
            .any(|e| matches!(e, Effect::FileSearch { .. })),
        "unexpected FileSearch on tick: {tick_effects:?}"
    );
    assert!(!state.file_search.is_loading());

    // Applying TriggerList populates the open `@` mention popup.
    let _ = state.apply_rpc(RpcOutcome::Triggers {
        session_id: SESSION.to_string(),
        query: Some("foo".to_string()),
        result: Ok(TriggerListResult {
            groups: vec![TriggerGroup {
                prefix: "@".to_string(),
                title: "Profiles".to_string(),
                kind: TriggerKind::Profile,
                items: vec![TriggerItem {
                    id: "foo-prof".to_string(),
                    label: "foo".to_string(),
                    insert_text: "@foo".to_string(),
                    description: "Foo profile".to_string(),
                    kind: TriggerKind::Profile,
                    group: None,
                    color: None,
                    disambiguator: None,
                }],
            }],
        }),
    });
    assert!(state.mention_popup_open());
    assert_eq!(state.triggers.items_of_kind(TriggerKind::Profile).len(), 1);
}

#[test]
fn read_only_busy_tab_blocks_cancel_on_esc_and_ctrl_c_while_preserving_side_panel_and_quit() {
    let mut state = quick_switch_state();
    state.read_only = true;
    state.running = true;
    assert!(state.session_busy());

    // Side panel still closes on Esc without emitting Cancel.
    state.side_panel = Some(loom_tui::SubagentSidePanel::loading("child-1"));
    let panel_effects = press(&mut state, key(KeyCode::Esc));
    assert!(panel_effects.is_empty());
    assert!(state.side_panel.is_none());

    // Esc on busy read-only tab rejects cancel and emits no Effect::Cancel.
    let esc_effects = press(&mut state, key(KeyCode::Esc));
    assert!(esc_effects.is_empty());
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|hint| hint.contains("read-only")),
        "expected read-only hint, got {:?}",
        state.status_hint
    );

    // Ctrl+C on empty busy read-only tab arms quit instead of emitting Effect::Cancel.
    let ctrl_c = KeyStroke::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let first_ctrl_c = press(&mut state, ctrl_c);
    assert!(first_ctrl_c.is_empty());
    assert!(state.quit_armed);
    assert!(!state.quit);
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|hint| hint.contains("read-only")),
        "expected read-only quit hint, got {:?}",
        state.status_hint
    );

    // Second Ctrl+C within QUIT_ARM_TIMEOUT quits cleanly.
    let second_ctrl_c = press(&mut state, ctrl_c);
    assert_eq!(second_ctrl_c, vec![Effect::Quit]);
    assert!(state.quit);
}
