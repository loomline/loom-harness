//! Regression tests for slash command gating, modal request generation
//! guards, capability checks, and approval quick-switch ordering.

use crate::app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{
    ArtifactListResult, ArtifactReadResult, ArtifactRef, BoardListResult, BoardMarkReadResult,
    BoardPostDto, BoardPostResult, BoardReadResult, BoardSummary, CommandAction, CommandActionKind,
    CommandInfo, CommandKind, CommandOutputAction, CommandRunResult, ExtensionListResult,
    ExtensionReloadResult, InteractionResolution, NamedArtifactEntry, PermissionModeDescriptor,
    PermissionModeRisk, PromptContent, SessionEvent, SessionEventParams, SessionListResult,
    SessionLoadResult, SessionPromptResult, SessionStatus, SessionTreeNode, SessionTreeResult,
    SubsessionDescriptor, SubsessionPhase, SubsessionState, TaskDescriptor, methods,
};
use loom_tui::app::{InspectorTab, Modal};
use loom_tui::{Effect, RpcOutcome};

fn command_with_action(name: &str, kind: CommandActionKind) -> CommandInfo {
    let mut info = command(name, name, CommandKind::Builtin);
    info.action = Some(CommandAction::new(kind));
    info
}

fn task_desc(id: &str, label: &str, state: &str) -> TaskDescriptor {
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
        interactive: false,
        artifact_ref: None,
    }
}

fn state_with_full_commands() -> loom_tui::AppState {
    let mut state = new_state();
    let mut caps = test_capabilities();
    caps.tasks = true;
    state.set_capabilities(caps);
    state.set_commands(vec![
        command_with_action("tree", CommandActionKind::PickTree),
        command_with_action("mode", CommandActionKind::PickPermissionMode),
        command_with_action("model", CommandActionKind::PickModel),
        command_with_action("compact", CommandActionKind::Compact),
        command_with_action("rename", CommandActionKind::RenameSession),
        command_with_action("fork", CommandActionKind::PickFork),
        command_with_action("new", CommandActionKind::NewSession),
        command_with_action("continue", CommandActionKind::ContinueSession),
        command_with_action("reload", CommandActionKind::ReloadExtensions),
        command_with_action("board", CommandActionKind::InspectBoard),
        command_with_action("artifacts", CommandActionKind::InspectArtifacts),
        command_with_action("agents", CommandActionKind::InspectSubsessions),
        command_with_action("sessions", CommandActionKind::PickSession),
        command_with_action("extensions", CommandActionKind::ListExtensions),
        command_with_action("usage", CommandActionKind::ShowUsage),
        command("custom", "custom server command", CommandKind::Extension),
    ]);
    state
}

#[test]
fn agents_modal_tab_switch_to_tasks_emits_list_and_read_output() {
    let mut state = state_with_full_commands();
    state.tasks = vec![task_desc("task-1", "build", "running")];
    let _ = run_slash(&mut state, "/agents");
    assert!(matches!(
        state.modals.top(),
        Some(Modal::Subsessions(modal)) if modal.active_tab == InspectorTab::Agents
    ));

    let effects = press(&mut state, key(KeyCode::Tab));
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::TaskList { session_id } if session_id == SESSION
        )),
        "expected TaskList effect, got {effects:?}"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::TaskReadOutput { session_id, task_id, offset: None }
                if session_id == SESSION && task_id == "task-1"
        )),
        "expected TaskReadOutput effect, got {effects:?}"
    );
}

#[test]
fn tree_command_warns_without_opening_modal_when_unsupported() {
    let mut state = state_with_full_commands();
    let mut caps = test_capabilities();
    caps.methods.retain(|m| m != methods::SESSION_TREE);
    state.set_capabilities(caps);

    let effects = run_slash(&mut state, "/tree");
    assert!(effects.is_empty());
    assert!(state.modals.is_empty());
    assert!(render(&mut state).contains("session tree is not supported"));
}

#[test]
fn command_run_submit_to_model_skips_history_and_refreshes_metadata() {
    let mut state = state_with_full_commands();

    let non_empty = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "brief".to_string(),
        result: Ok(CommandRunResult {
            output: "summarize workspace".to_string(),
            command: Some(command("brief", "brief", CommandKind::Template)),
            output_action: CommandOutputAction::SubmitToModel,
        }),
    });
    assert!(matches!(
        non_empty.first(),
        Some(Effect::Prompt {
            record_history: false,
            content,
            ..
        }) if content == &[PromptContent::Text { text: "summarize workspace".to_string() }]
    ));
    assert!(non_empty.contains(&Effect::RefreshSnapshot));
    assert!(non_empty.contains(&Effect::RefreshCommands));
    assert!(non_empty.contains(&Effect::LoadModels));

    let empty = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "brief".to_string(),
        result: Ok(CommandRunResult {
            output: "   ".to_string(),
            command: Some(command("brief", "brief", CommandKind::Template)),
            output_action: CommandOutputAction::SubmitToModel,
        }),
    });
    assert!(!empty.iter().any(|e| matches!(e, Effect::Prompt { .. })));
    assert!(empty.contains(&Effect::RefreshSnapshot));
    assert!(empty.contains(&Effect::RefreshCommands));
    assert!(empty.contains(&Effect::LoadModels));

    let normal = submit_text(&mut state, "user question");
    assert!(matches!(
        normal.as_slice(),
        [Effect::Prompt {
            record_history: true,
            ..
        }]
    ));
}

#[test]
fn cross_session_prompt_reload_refresh_extension_and_delete_outcomes_are_ignored() {
    let mut state = state_with_full_commands();

    // Cross-session prompt queued hint and failure must not affect current tab.
    let effects = state.apply_rpc(RpcOutcome::Prompt {
        session_id: "other-session".to_string(),
        prompt_id: 99,
        result: Ok(SessionPromptResult {
            turn_id: None,
            queued: true,
        }),
    });
    assert!(effects.is_empty());
    assert!(state.status_hint.is_none());

    let effects = state.apply_rpc(RpcOutcome::Prompt {
        session_id: "other-session".to_string(),
        prompt_id: 100,
        result: Err(rpc_error()),
    });
    assert!(effects.is_empty());
    assert!(!render(&mut state).contains("prompt:"));

    // Cross-session Refreshed(Err), Reloaded(Err), Extensions, ExtensionsReloaded, Deleted(Err).
    let _ = state.apply_rpc(RpcOutcome::Refreshed {
        session_id: "other-session".to_string(),
        result: Err(rpc_error()),
    });
    let _ = state.apply_rpc(RpcOutcome::Reloaded {
        session_id: "other-session".to_string(),
        result: Err(rpc_error()),
    });
    let _ = state.apply_rpc(RpcOutcome::Extensions {
        session_id: "other-session".to_string(),
        result: Ok(ExtensionListResult {
            generation: 1,
            extensions: Vec::new(),
        }),
    });
    let _ = state.apply_rpc(RpcOutcome::Extensions {
        session_id: "other-session".to_string(),
        result: Err(rpc_error()),
    });
    let _ = state.apply_rpc(RpcOutcome::ExtensionsReloaded {
        session_id: "other-session".to_string(),
        result: Ok(ExtensionReloadResult {
            reloaded: true,
            diagnostics: Vec::new(),
        }),
    });
    let _ = state.apply_rpc(RpcOutcome::ExtensionsReloaded {
        session_id: "other-session".to_string(),
        result: Err(rpc_error()),
    });
    let _ = state.apply_rpc(RpcOutcome::Deleted {
        origin_session_id: "other-session".to_string(),
        session_id: "third-session".to_string(),
        result: Err(rpc_error()),
    });
    let _ = state.apply_rpc(RpcOutcome::StatusHint {
        session_id: "other-session".to_string(),
        hint: "stale hint".to_string(),
    });
    let _ = state.apply_rpc(RpcOutcome::Error {
        session_id: Some("other-session".to_string()),
        context: "stale op",
        error: rpc_error(),
    });
    assert!(state.modals.is_empty());
    assert!(state.status_hint.is_none());
    let rendered = render(&mut state);
    assert!(
        !rendered.contains("boom"),
        "unexpected error in:\n{rendered}"
    );
    assert!(!rendered.contains("extensions reloaded"));

    // Sanity check: same-session Refreshed(Ok) still works.
    let mut fresh = snapshot();
    fresh.seq = 50;
    fresh.info.model = Some("updated-model".to_string());
    let _ = state.apply_rpc(RpcOutcome::Refreshed {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult { snapshot: fresh }),
    });
    assert_eq!(state.info.model.as_deref(), Some("updated-model"));
}

#[test]
fn stale_modal_generation_outcomes_are_ignored_for_sessions_board_and_artifacts() {
    let mut state = state_with_full_commands();

    // Sessions: close & reopen picker -> stale request id is ignored.
    let first_eff = run_slash(&mut state, "/sessions");
    let first_req = match first_eff.as_slice() {
        [Effect::LoadSessions { request_id }] => *request_id,
        other => panic!("expected LoadSessions, got {other:?}"),
    };
    state.modals.pop();
    let second_eff = run_slash(&mut state, "/sessions");
    let second_req = match second_eff.as_slice() {
        [Effect::LoadSessions { request_id }] => *request_id,
        other => panic!("expected LoadSessions, got {other:?}"),
    };
    assert_ne!(first_req, second_req);
    let _ = state.apply_rpc(RpcOutcome::Sessions {
        session_id: SESSION.to_string(),
        request_id: first_req,
        result: Ok(SessionListResult {
            sessions: vec![session_entry("stale-session", Some("Stale"))],
        }),
    });
    match state.modals.top() {
        Some(Modal::SessionPicker {
            entries, loading, ..
        }) => {
            assert!(entries.is_empty());
            assert!(*loading);
        }
        other => panic!("expected SessionPicker, got {other:?}"),
    }
    state.modals.clear();

    // Board: reopen modal -> stale BoardList / BoardRead / BoardPosted / BoardMarkedRead ignored.
    let b1 = run_slash(&mut state, "/board");
    let (b1_modal, b1_req) = match b1.as_slice() {
        [
            Effect::LoadBoards {
                modal_id,
                request_id,
            },
        ] => (*modal_id, *request_id),
        other => panic!("expected LoadBoards, got {other:?}"),
    };
    state.modals.pop();
    let b2 = run_slash(&mut state, "/board");
    let (b2_modal, _b2_req) = match b2.as_slice() {
        [
            Effect::LoadBoards {
                modal_id,
                request_id,
            },
        ] => (*modal_id, *request_id),
        other => panic!("expected LoadBoards, got {other:?}"),
    };
    assert_ne!(b1_modal, b2_modal);
    let _ = state.apply_rpc(RpcOutcome::BoardList {
        session_id: SESSION.to_string(),
        modal_id: b1_modal,
        request_id: b1_req,
        result: Ok(BoardListResult {
            boards: vec![BoardSummary {
                board_id: "stale-board".to_string(),
                scope_id: "s".to_string(),
                title: "Stale".to_string(),
                latest_seq: 1,
                unread_count: 1,
            }],
        }),
    });
    let _ = state.apply_rpc(RpcOutcome::BoardRead {
        session_id: SESSION.to_string(),
        modal_id: b1_modal,
        request_id: 99,
        result: Ok(BoardReadResult {
            board_id: "stale-board".to_string(),
            posts: Vec::new(),
            unread_from_seq: None,
            unread_count: 0,
            latest_seq: 0,
            adjacency: Vec::new(),
        }),
    });
    let _ = state.apply_rpc(RpcOutcome::BoardPosted {
        session_id: SESSION.to_string(),
        modal_id: b1_modal,
        result: Ok(BoardPostResult {
            post: BoardPostDto {
                seq: 1,
                post_id: "p1".to_string(),
                board_id: "stale-board".to_string(),
                sender: "alpha".to_string(),
                recipients: Vec::new(),
                mentions: Vec::new(),
                body: "stale".to_string(),
                reply_to: None,
                created_at_ms: 1,
            },
        }),
    });
    let _ = state.apply_rpc(RpcOutcome::BoardMarkedRead {
        session_id: SESSION.to_string(),
        modal_id: b1_modal,
        board_id: "stale-board".to_string(),
        result: Ok(BoardMarkReadResult { last_read_seq: 1 }),
    });
    match state.modals.top() {
        Some(Modal::Board(board)) => {
            assert!(board.boards.is_empty());
            assert!(board.posts.is_empty());
            assert!(board.loading);
        }
        other => panic!("expected Board modal, got {other:?}"),
    }
    state.modals.clear();

    // Artifacts (including truncated tool output modal): stale list/preview ignored.
    let a1 = run_slash(&mut state, "/artifacts");
    let (a1_modal, a1_req) = match a1.as_slice() {
        [
            Effect::LoadArtifacts {
                modal_id,
                request_id,
                ..
            },
        ] => (*modal_id, *request_id),
        other => panic!("expected LoadArtifacts, got {other:?}"),
    };
    state.modals.pop();
    let _ = state.handle_session_event(&SessionEventParams {
        session_id: SESSION.to_string(),
        log_epoch: 1,
        seq: 11,
        event_id: "ev-tool".to_string(),
        timestamp: 10,
        execution: None,
        frame: None,
        event: SessionEvent::ToolEnd {
            tool_call_id: "call-1".to_string(),
            tool_name: "dump".to_string(),
            result: loom_app_client::ToolResult::text("partial"),
            is_error: false,
            error: None,
            duration_ms: Some(1),
            truncated: Some(loom_protocol::TruncatedOutput {
                total_bytes: 512,
                artifact_ref: ArtifactRef {
                    id: "art-trunc".to_string(),
                    location: "/tmp/blob".to_string(),
                    bytes: 512,
                    sha256: None,
                },
            }),
        },
    });
    let trunc_eff = press(
        &mut state,
        loom_tui::KeyStroke::new(KeyCode::Char('i'), crossterm::event::KeyModifiers::ALT),
    );
    let (trunc_modal, trunc_req) = match trunc_eff.as_slice() {
        [
            Effect::LoadArtifactPreview {
                modal_id,
                request_id,
                ..
            },
        ] => (*modal_id, *request_id),
        other => panic!("expected LoadArtifactPreview, got {other:?}"),
    };
    assert_ne!(a1_modal, trunc_modal);
    let _ = state.apply_rpc(RpcOutcome::ArtifactList {
        session_id: SESSION.to_string(),
        modal_id: a1_modal,
        request_id: a1_req,
        result: Ok(ArtifactListResult {
            artifacts: vec![NamedArtifactEntry {
                id: "stale".to_string(),
                scope_id: SESSION.to_string(),
                name: "stale.txt".to_string(),
                kind: "text".to_string(),
                artifact_id: "art-trunc".to_string(),
                byte_len: 5,
                media_type: "text/plain".to_string(),
                version: 1,
                author: None,
                created_at_ms: 0,
            }],
        }),
    });
    // Even with matching artifact_id, wrong modal_id / request_id is dropped.
    let _ = state.apply_rpc(RpcOutcome::ArtifactPreview {
        session_id: SESSION.to_string(),
        modal_id: a1_modal,
        request_id: trunc_req,
        artifact_id: "art-trunc".to_string(),
        result: Ok(ArtifactReadResult {
            data_base64: "c3RhbGU=".to_string(),
            total_bytes: 5,
            next_offset: None,
        }),
    });
    let _ = state.apply_rpc(RpcOutcome::ArtifactPreview {
        session_id: SESSION.to_string(),
        modal_id: trunc_modal,
        request_id: trunc_req + 99,
        artifact_id: "art-trunc".to_string(),
        result: Ok(ArtifactReadResult {
            data_base64: "c3RhbGU=".to_string(),
            total_bytes: 5,
            next_offset: None,
        }),
    });
    match state.modals.top() {
        Some(Modal::Artifacts(modal)) => {
            assert_eq!(modal.artifacts.len(), 1);
            assert_eq!(modal.artifacts[0].id, "call-1");
            assert!(modal.preview.is_none());
            assert!(modal.preview_loading);
        }
        other => panic!("expected Artifacts modal, got {other:?}"),
    }
}

#[test]
fn read_only_tabs_allow_inspection_and_block_mutating_commands() {
    let mut cold = state_with_full_commands();
    cold.read_only = true;

    let mut killed = state_with_full_commands();
    killed.status = SessionStatus::Killed;
    killed.read_only = true;

    let mut non_interactive_child = state_with_full_commands();
    non_interactive_child.subsession = Some(SubsessionDescriptor {
        child_session_id: SESSION.to_string(),
        parent_session_id: "parent".to_string(),
        root_session_id: None,
        label: "worker".to_string(),
        description: String::new(),
        state: SubsessionState::Running,
        pause_reason: None,
        phase: SubsessionPhase::Running,
        started_at_ms: None,
        ended_at_ms: None,
        duration_ms: None,
        model: None,
        color: None,
        tool_use_id: None,
        pending_approvals: 0,
        interactive: false,
        depth: None,
        usage: None,
        last_activity_at_ms: None,
        current_activity: None,
        error: None,
    });
    non_interactive_child.read_only = true;

    for state in [&mut cold, &mut killed, &mut non_interactive_child] {
        // Blocked mutating commands.
        for cmd in [
            "/custom arg",
            "/unknown-cmd",
            "/dequeue",
            "/rename next",
            "/continue",
            "/mode auto",
            "/model gpt-5",
            "/compact",
            "/fork",
            "/new",
            "/reload",
            "/tasks stop t-1",
        ] {
            let effects = run_slash(state, cmd);
            assert!(
                effects.is_empty(),
                "expected {cmd} blocked on read-only tab, got {effects:?}"
            );
            assert!(
                state
                    .status_hint
                    .as_deref()
                    .is_some_and(|h| h.contains("read-only")),
                "expected read-only warning for {cmd}, got {:?}",
                state.status_hint
            );
            state.status_hint = None;
        }

        // SubmitToModel from command/run is also blocked on read-only tabs.
        let submit_effects = state.apply_rpc(RpcOutcome::CommandRun {
            session_id: SESSION.to_string(),
            name: "brief".to_string(),
            result: Ok(CommandRunResult {
                output: "run me".to_string(),
                command: None,
                output_action: CommandOutputAction::SubmitToModel,
            }),
        });
        assert!(submit_effects.is_empty());

        // Allowed read-only commands.
        let _ = run_slash(state, "/help");
        assert!(matches!(state.modals.top(), Some(Modal::Info { .. })));
        state.modals.pop();

        let _ = run_slash(state, "/tasks");
        assert!(matches!(state.modals.top(), Some(Modal::Subsessions(_))));
        state.modals.pop();

        let _ = run_slash(state, "/board");
        assert!(matches!(state.modals.top(), Some(Modal::Board(_))));
        state.modals.pop();

        let _ = run_slash(state, "/artifacts");
        assert!(matches!(state.modals.top(), Some(Modal::Artifacts(_))));
        state.modals.pop();

        // /tree opens view-only; mutating actions (Enter/f) are blocked.
        let _ = run_slash(state, "/tree");
        assert!(matches!(state.modals.top(), Some(Modal::TreePicker { .. })));
        let _ = state.apply_rpc(RpcOutcome::Tree {
            session_id: SESSION.to_string(),
            result: Ok(SessionTreeResult {
                session_id: SESSION.to_string(),
                leaf: Some("n1".to_string()),
                active_path: vec!["n1".to_string()],
                nodes: vec![SessionTreeNode {
                    id: "n1".to_string(),
                    parent_id: None,
                    kind: "message".to_string(),
                    role: Some("user".to_string()),
                    label: Some("hi".to_string()),
                    user_label: None,
                    summary: None,
                    on_path: true,
                }],
            }),
        });
        let switch_effects = press(state, key(KeyCode::Enter));
        assert!(switch_effects.is_empty());
        let fork_effects = press(state, key(KeyCode::Char('f')));
        assert!(fork_effects.is_empty());
        state.modals.pop();

        let quit_effects = run_slash(state, "/quit");
        assert_eq!(quit_effects, vec![Effect::Quit]);
    }
}

#[test]
fn mode_picker_and_errors_fall_back_to_descriptor_ids_when_mode_list_empty() {
    let mut state = state_with_full_commands();
    let mut caps = test_capabilities();
    caps.permission_modes.clear();
    caps.permission_mode_descriptors = vec![
        PermissionModeDescriptor {
            id: "plan".to_string(),
            label: Some("Plan".to_string()),
            risk: Some(PermissionModeRisk::Low),
            cycle_eligible: true,
            ..Default::default()
        },
        PermissionModeDescriptor {
            id: "yolo".to_string(),
            label: Some("YOLO".to_string()),
            risk: Some(PermissionModeRisk::High),
            disabled_reason: Some("policy lock".to_string()),
            ..Default::default()
        },
    ];
    state.set_capabilities(caps);

    let _ = run_slash(&mut state, "/mode bogus");
    assert!(render(&mut state).contains("plan, yolo"));

    let _ = run_slash(&mut state, "/mode");
    match state.modals.top() {
        Some(Modal::PermissionModePicker { modes, .. }) => {
            assert_eq!(modes, &vec!["plan".to_string(), "yolo".to_string()]);
        }
        other => panic!("expected PermissionModePicker, got {other:?}"),
    }

    // Selecting a disabled mode shows warning notice / status hint and stays open.
    press(&mut state, key(KeyCode::Down));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(effects.is_empty());
    assert!(matches!(
        state.modals.top(),
        Some(Modal::PermissionModePicker { .. })
    ));
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|h| h.contains("policy lock")),
        "expected disabled reason in status_hint, got {:?}",
        state.status_hint
    );
}

#[test]
fn continue_rejects_healthy_non_resumable_session() {
    let mut state = state_with_full_commands();
    state.status = SessionStatus::Idle;
    state.resumable = false;
    state.pause_reason = None;

    let effects = run_slash(&mut state, "/continue");
    assert!(effects.is_empty());
    assert!(render(&mut state).contains("not paused or resumable"));
}

#[test]
fn tasks_command_supports_list_stop_and_reports_usage_errors() {
    let mut state = state_with_full_commands();
    let list_effects = run_slash(&mut state, "/tasks list");
    assert!(
        list_effects
            .iter()
            .any(|e| matches!(e, Effect::TaskList { .. }))
    );
    assert!(matches!(state.modals.top(), Some(Modal::Subsessions(_))));
    state.modals.pop();

    let stop_effects = run_slash(&mut state, "/tasks stop task-9");
    assert_eq!(
        stop_effects,
        vec![Effect::TaskStop {
            session_id: SESSION.to_string(),
            task_id: "task-9".to_string(),
            reason: None,
        }]
    );

    let bad_effects = run_slash(&mut state, "/tasks stop a b");
    assert!(bad_effects.is_empty());
    assert!(render(&mut state).contains("usage: /tasks [list|stop <task_id>]"));
}

#[test]
fn file_search_is_suppressed_without_capability() {
    let mut state = state_with_full_commands();
    let mut caps = test_capabilities();
    caps.methods.retain(|m| {
        m != methods::FILES_SEARCH
            && m != methods::FILES_SEARCH_CANCEL
            && m != methods::TRIGGER_LIST
    });
    state.set_capabilities(caps);

    state.composer.set_text("@src/li");
    assert!(state.sync_file_search().is_empty());
    assert!(!state.file_search.is_open());

    let tab_effects = press(&mut state, key(KeyCode::Tab));
    assert!(
        !tab_effects
            .iter()
            .any(|e| matches!(e, Effect::FileSearch { .. }))
    );
    assert!(!state.file_search.is_open());

    state.composer.set_text("./src/li");
    let tab_effects = press(&mut state, key(KeyCode::Tab));
    assert!(
        !tab_effects
            .iter()
            .any(|e| matches!(e, Effect::FileSearch { .. }))
    );

    let tick_effects = state.handle_tick();
    assert!(!tick_effects.iter().any(|e| matches!(
        e,
        Effect::FileSearch { .. } | Effect::FileSearchCancel { .. }
    )));
}

#[test]
fn display_reflow_rejects_extra_arguments() {
    let mut state = state_with_full_commands();
    let before = state.inline_reflow_mode;
    let effects = run_slash(&mut state, "/display reflow always extra");
    assert!(effects.is_empty());
    assert_eq!(state.inline_reflow_mode, before);
    assert!(render(&mut state).contains("usage: /display reflow [off|nonmux|always]"));
}

#[test]
fn approval_quick_switch_waits_for_permission_mode_commit_and_preserves_correlation() {
    let mut state = state_with_full_commands();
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

    let mut interaction = approval("int-qs");
    interaction.session_id = Some(SESSION.to_string());
    interaction.invocation_id = Some("inv-1".to_string());
    interaction.operation_id = Some("op-1".to_string());
    interaction.attempt = Some(2);
    interaction.argument_digest = Some("sha256:deadbeef".to_string());
    let _ = state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: interaction.clone(),
        },
    ));

    // Pressing `g` emits ONLY SetPermissionMode first (no ResolveInteraction race).
    let effects = press(&mut state, key(KeyCode::Char('g')));
    let qs_id = match effects.as_slice() {
        [
            Effect::SetPermissionMode {
                mode,
                quick_switch_id: Some(id),
            },
        ] if mode == "edit" => *id,
        other => panic!("expected quick-switch SetPermissionMode(edit), got {other:?}"),
    };
    assert!(state.modals.is_empty());

    // Committing the mode emits ResolveInteraction with all correlation fields preserved.
    let resolve_effects = state.apply_rpc(RpcOutcome::PermissionModeSet {
        session_id: SESSION.to_string(),
        quick_switch_id: Some(qs_id),
        result: Ok("edit".to_string()),
    });
    assert!(matches!(
        resolve_effects.as_slice(),
        [Effect::ResolveInteraction {
            interaction_id,
            session_id,
            invocation_id,
            operation_id,
            attempt,
            argument_digest,
            resolution: InteractionResolution::Approved {
                grant_scope: Some(loom_app_client::GrantScope::Once),
            },
        }] if interaction_id == "int-qs"
            && session_id.as_deref() == Some(SESSION)
            && invocation_id.as_deref() == Some("inv-1")
            && operation_id.as_deref() == Some("op-1")
            && *attempt == Some(2)
            && argument_digest.as_deref() == Some("sha256:deadbeef")
    ));

    // On PermissionModeSet(Err), the approval is re-queued instead of resolved.
    state.info.permission_mode = Some("ask".to_string());
    let _ =
        state.handle_session_event(&event(12, SessionEvent::InteractionPending { interaction }));
    let effects = press(&mut state, key(KeyCode::Char('g')));
    let qs_id2 = match effects.as_slice() {
        [
            Effect::SetPermissionMode {
                mode,
                quick_switch_id: Some(id),
            },
        ] if mode == "edit" => *id,
        other => panic!("expected quick-switch SetPermissionMode(edit), got {other:?}"),
    };
    assert_ne!(qs_id, qs_id2);
    let fail_effects = state.apply_rpc(RpcOutcome::PermissionModeSet {
        session_id: SESSION.to_string(),
        quick_switch_id: Some(qs_id2),
        result: Err(rpc_error()),
    });
    assert!(fail_effects.is_empty());
    assert!(state.modals.has_interaction("int-qs"));
}
