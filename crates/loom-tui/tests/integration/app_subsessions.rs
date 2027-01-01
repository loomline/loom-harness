use crate::app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    CommandAction, CommandActionKind, CommandInfo, CommandKind, CommandOutputAction, ContentBlock,
    FileSearchMatch, FileSearchResult, InteractionResolution, Message, PendingInteraction,
    PromptContent, SessionEvent, SessionEventParams, SessionListEntry, SessionListResult,
    SessionRelationship, SessionStatus, StreamingBehavior, SubsessionDescriptor, SubsessionPhase,
    SubsessionState, TriggerGroup, TriggerItem, TriggerKind, TriggerListResult,
};
use loom_tui::{
    Action, AppState, Atom, CellKind, Effect, FILE_SEARCH_DEBOUNCE_TICKS, KeyStroke, Modal,
    ProfileAction, RpcOutcome, SessionTarget, SubsessionsModalMode, TerminalMode, Theme, compose,
    render_frame,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use serde_json::json;

fn descriptor(
    child_id: &str,
    parent_id: &str,
    label: &str,
    state: SubsessionState,
    phase: SubsessionPhase,
    interactive: bool,
) -> SubsessionDescriptor {
    SubsessionDescriptor {
        child_session_id: child_id.to_string(),
        parent_session_id: parent_id.to_string(),
        root_session_id: None,
        label: label.to_string(),
        description: format!("Task for {label}"),
        state,
        pause_reason: None,
        phase,
        started_at_ms: Some(1_000),
        ended_at_ms: None,
        duration_ms: Some(12_400),
        model: Some("test-model".to_string()),
        color: Some("accent".to_string()),
        tool_use_id: None,
        pending_approvals: 0,
        interactive,
        depth: None,
        usage: None,
        last_activity_at_ms: None,
        current_activity: None,
        error: None,
    }
}

fn event_params(session_id: &str, seq: u64, event: SessionEvent) -> SessionEventParams {
    event_params_epoch(session_id, 1, seq, event)
}

fn event_params_epoch(
    session_id: &str,
    log_epoch: u64,
    seq: u64,
    event: SessionEvent,
) -> SessionEventParams {
    SessionEventParams {
        session_id: session_id.to_string(),
        log_epoch,
        seq,
        event_id: format!("{session_id}-{log_epoch}-{seq}"),
        timestamp: 1_700_000_000_000 + seq,
        execution: None,
        frame: None,
        event,
    }
}

fn frame_text(state: &mut AppState, width: u16, height: u16) -> String {
    let theme = Theme::dark();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render_frame(frame, state, &theme))
        .expect("draw frame");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            let mut line = String::new();
            for x in 0..width {
                line.push_str(buffer[(x, y)].symbol());
            }
            line.trim_end_matches(' ').to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn alt_shift_o() -> KeyStroke {
    KeyStroke::new(KeyCode::Char('O'), KeyModifiers::ALT | KeyModifiers::SHIFT)
}

fn alt_a() -> KeyStroke {
    KeyStroke::new(KeyCode::Char('a'), KeyModifiers::ALT)
}

fn inspect_command() -> CommandInfo {
    CommandInfo {
        name: "dir".to_string(),
        description: "Inspect subsessions".to_string(),
        kind: CommandKind::Builtin,
        source: None,
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: Some(CommandAction::new(CommandActionKind::InspectSubsessions)),
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    }
}

fn jump_command() -> CommandInfo {
    CommandInfo {
        name: "jump".to_string(),
        description: "Jump to pending approval".to_string(),
        kind: CommandKind::Builtin,
        source: None,
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: Some(CommandAction::new(CommandActionKind::JumpPendingApproval)),
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    }
}

fn run_slash(state: &mut AppState, cmd: &str) -> Vec<Effect> {
    state.composer.set_text(cmd);
    state.palette.reset();
    press(state, key(KeyCode::Enter))
}

fn child_approval(id: &str, child_id: &str, label: &str) -> PendingInteraction {
    PendingInteraction::tool_approval(id, "call-9", "shell", json!({"cmd": "ls"}), None)
        .with_session_id(child_id)
        .with_parent_session_id(SESSION)
        .with_source_label(label)
}

#[test]
fn subsession_updated_tracks_parent_children_and_flips_child_tab_read_only_on_killed() {
    let mut parent = new_state();
    let child_desc = descriptor(
        "child-1",
        SESSION,
        "worker",
        SubsessionState::Running,
        SubsessionPhase::Running,
        true,
    );
    parent.handle_session_event(&event_params(
        SESSION,
        11,
        SessionEvent::SubsessionUpdated {
            descriptor: child_desc.clone(),
        },
    ));
    assert_eq!(parent.subsessions.len(), 1);
    assert_eq!(parent.subsessions[0].state, SubsessionState::Running);

    // Bottom vertical agent strip and transcript card both render without errors.
    let rendered = frame_text(&mut parent, 100, 20);
    assert!(rendered.contains("main"), "{rendered}");
    assert!(rendered.contains("running"), "{rendered}");
    assert!(rendered.contains("worker"), "{rendered}");
    assert!(rendered.contains("test-model"), "{rendered}");
    assert!(rendered.contains("12.4s"), "{rendered}");
    assert!(
        parent
            .transcript
            .cells()
            .iter()
            .any(|cell| matches!(cell.kind(), CellKind::SubsessionCard { .. }))
    );

    // A child tab opened interactively starts writable while Running.
    let mut child_snap = snapshot();
    child_snap.session_id = "child-1".to_string();
    child_snap.status = SessionStatus::Running;
    child_snap.subsession = Some(child_desc.clone());
    let mut child_tab = state_with(&child_snap);
    assert!(!child_tab.read_only);
    assert_eq!(child_tab.read_only_label(), None);

    // Flipping to Killed immediately makes the child tab read-only and blocks submit.
    let mut killed = child_desc;
    killed.state = SubsessionState::Killed;
    killed.phase = SubsessionPhase::Finished;
    child_tab.handle_session_event(&event_params(
        "child-1",
        11,
        SessionEvent::SubsessionUpdated { descriptor: killed },
    ));
    assert!(child_tab.read_only);
    assert_eq!(child_tab.status, SessionStatus::Killed);
    assert_eq!(child_tab.read_only_label(), Some("read-only (killed)"));

    type_text(&mut child_tab, "try to send");
    let effects = press(&mut child_tab, key(KeyCode::Enter));
    assert!(effects.is_empty(), "read-only tab must not submit prompts");
    assert!(
        child_tab
            .status_hint
            .as_deref()
            .is_some_and(|hint| hint.contains("read-only"))
    );

    let child_rendered = frame_text(&mut child_tab, 100, 20);
    assert!(
        child_rendered.contains("read-only (killed)"),
        "{child_rendered}"
    );

    // Local /help command remains available on read-only tabs.
    let _ = run_slash(&mut child_tab, "/help");
    assert!(matches!(child_tab.modals.top(), Some(Modal::Info { .. })));
}

#[test]
fn non_blocking_child_approval_badge_and_jump_hide_always_allow() {
    let mut state = new_state();
    state.set_commands(vec![jump_command()]);
    state.handle_session_event(&event_params(
        SESSION,
        11,
        SessionEvent::SubsessionUpdated {
            descriptor: descriptor(
                "child-a",
                SESSION,
                "alpha",
                SubsessionState::Running,
                SubsessionPhase::Running,
                true,
            ),
        },
    ));

    // Bubbled approval for child-a arrives on the child's own envelope, epoch,
    // and sequence; handle_session_event ignores it and handle_child_session_event
    // records it without opening a blocking modal or disturbing parent cursor.
    let cursor_before = state.cursor().cloned();
    let pending = child_approval("apr-child-1", "child-a", "alpha");
    let pending_params = event_params_epoch(
        "child-a",
        99,
        7,
        SessionEvent::InteractionPending {
            interaction: pending,
        },
    );
    assert!(state.handle_session_event(&pending_params).is_empty());
    assert_eq!(state.child_pending_approval_count(), 0);
    assert!(state.handle_child_session_event(&pending_params));
    assert_eq!(state.cursor(), cursor_before.as_ref());
    assert!(
        matches!(
            state.modals.top(),
            Some(Modal::Approval { interaction, .. }) if interaction.id == "apr-child-1"
        ),
        "child approval must immediately open Modal::Approval"
    );
    assert_eq!(state.child_pending_approval_count(), 1);
    assert_eq!(state.subsessions[0].pending_approvals, 1);

    let rendered = frame_text(&mut state, 100, 20);
    assert!(rendered.contains("1 approval needed"), "{rendered}");

    // Quick-jump via Alt+A keeps focus on the pending approval modal.
    let effects = press(&mut state, alt_a());
    assert!(effects.is_empty());
    assert!(matches!(state.modals.top(), Some(Modal::Approval { .. })));

    let modal_text = frame_text(&mut state, 100, 20);
    assert!(modal_text.contains("[alpha / child-a]"), "{modal_text}");
    assert!(
        !modal_text.contains("Always allow"),
        "child approvals must hide Always allow:\n{modal_text}"
    );

    // Pressing 'a' must be ignored for child approvals.
    let effects = press(&mut state, ch('a'));
    assert!(effects.is_empty());
    assert!(matches!(state.modals.top(), Some(Modal::Approval { .. })));

    // Arrow Right skips ApproveAlways and lands directly on Deny.
    press(&mut state, key(KeyCode::Right));
    if let Some(Modal::Approval { selected, .. }) = state.modals.top() {
        assert_eq!(*selected, loom_tui::ApprovalChoice::Deny);
    } else {
        panic!("expected approval modal");
    }

    // Pressing 'y' resolves against the authoritative child_session_id.
    let effects = press(&mut state, ch('y'));
    assert_eq!(
        effects,
        vec![Effect::ResolveInteraction {
            interaction_id: "apr-child-1".to_string(),
            session_id: Some("child-a".to_string()),
            invocation_id: None,
            operation_id: None,
            attempt: None,
            argument_digest: None,
            resolution: InteractionResolution::approved(),
        }]
    );

    // Resolution event on child-a's envelope clears child_pending_approvals and
    // descriptor badge without touching the parent cursor.
    assert!(state.handle_child_session_event(&event_params_epoch(
        "child-a",
        99,
        8,
        SessionEvent::InteractionResolved {
            interaction_id: "apr-child-1".to_string(),
            resolution: InteractionResolution::approved(),
        },
    )));
    assert_eq!(state.cursor(), cursor_before.as_ref());
    assert_eq!(state.child_pending_approval_count(), 0);
    assert_eq!(state.subsessions[0].pending_approvals, 0);

    // CommandActionKind::JumpPendingApproval works cleanly when empty too.
    let _ = run_slash(&mut state, "/jump");
    assert!(state.modals.is_empty());
    assert_eq!(
        state.status_hint.as_deref(),
        Some("no pending child approvals")
    );
}

#[test]
fn inspect_subsessions_modal_lists_filters_stops_opens_and_creates_with_profile() {
    let mut state = new_state();
    state.set_commands(vec![inspect_command()]);
    state.handle_session_event(&event_params(
        SESSION,
        11,
        SessionEvent::SubsessionUpdated {
            descriptor: descriptor(
                "child-run",
                SESSION,
                "builder",
                SubsessionState::Running,
                SubsessionPhase::Running,
                true,
            ),
        },
    ));
    state.handle_session_event(&event_params(
        SESSION,
        12,
        SessionEvent::SubsessionUpdated {
            descriptor: descriptor(
                "child-dead",
                SESSION,
                "archived",
                SubsessionState::Killed,
                SubsessionPhase::Finished,
                false,
            ),
        },
    ));
    assert!(state.handle_child_session_event(&event_params_epoch(
        "child-run",
        99,
        1,
        SessionEvent::InteractionPending {
            interaction: child_approval("apr-run", "child-run", "builder"),
        },
    )));
    // Dismiss the auto-opened approval modal so the user can open /dir while
    // the pending approval badge remains tracked.
    assert!(matches!(state.modals.top(), Some(Modal::Approval { .. })));
    let _ = press(&mut state, key(KeyCode::Esc));

    // Dispatch via generic CommandActionKind::InspectSubsessions (no hardcoded /agents).
    let effects = run_slash(&mut state, "/dir");
    assert!(effects.contains(&Effect::LoadSubsessions {
        parent_session_id: SESSION.to_string()
    }));
    assert!(effects.contains(&Effect::LoadTriggers {
        session_id: SESSION.to_string(),
        query: None,
    }));

    // Merge server session/list + trigger/list profile definitions.
    state.apply_rpc(RpcOutcome::Subsessions {
        parent_session_id: SESSION.to_string(),
        result: Ok(SessionListResult {
            sessions: vec![SessionListEntry {
                session_id: "child-run".to_string(),
                name: Some("builder".to_string()),
                leaf: None,
                entry_count: 10,
                message_count: 6,
                updated_at: None,
                model: Some("test-model".to_string()),
                last_user_message: None,
                status: None,
                resumable: false,
                relationship: Some(SessionRelationship {
                    parent_session_id: Some(SESSION.to_string()),
                    kind: Some("subsession".to_string()),
                }),
                subsession: None,
            }],
        }),
    });
    state.apply_rpc(RpcOutcome::Triggers {
        session_id: SESSION.to_string(),
        query: None,
        result: Ok(TriggerListResult {
            groups: vec![TriggerGroup {
                prefix: "@".to_string(),
                kind: TriggerKind::Profile,
                title: "Profiles".to_string(),
                items: vec![TriggerItem {
                    id: "research".to_string(),
                    label: "research".to_string(),
                    insert_text: "@research".to_string(),
                    description: "Read-only profile".to_string(),
                    kind: TriggerKind::Profile,
                    group: None,
                    color: Some("status".to_string()),
                    disambiguator: None,
                }],
            }],
        }),
    });

    let modal_rendered = frame_text(&mut state, 100, 24);
    assert!(modal_rendered.contains("Subsessions"), "{modal_rendered}");
    assert!(modal_rendered.contains("builder"), "{modal_rendered}");
    assert!(modal_rendered.contains("archived"), "{modal_rendered}");
    assert!(modal_rendered.contains("!1 approval"), "{modal_rendered}");

    // 'x' stops the running child without closing the modal.
    let effects = press(&mut state, ch('x'));
    assert_eq!(
        effects,
        vec![Effect::CancelSession("child-run".to_string())]
    );
    assert!(matches!(state.modals.top(), Some(Modal::Subsessions(_))));

    // 'a' closes the inspector and opens the approval modal for child-run.
    let effects = press(&mut state, ch('a'));
    assert!(effects.is_empty());
    assert!(matches!(
        state.modals.top(),
        Some(Modal::Approval { interaction, .. }) if interaction.id == "apr-run"
    ));
    // Close approval modal to continue testing inspector actions.
    state.modals.pop();

    // Re-open inspector; navigate to killed child and Enter opens cold ReadOnly tab.
    let _ = run_slash(&mut state, "/dir");
    press(&mut state, key(KeyCode::Down));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::OpenSessionInNewTab {
            target: SessionTarget::ReadOnly("child-dead".to_string()),
        }]
    );

    // Re-open inspector; 'n' opens profile picker -> Enter creates with profile.
    let _ = run_slash(&mut state, "/dir");
    let _ = press(&mut state, ch('n'));
    assert!(matches!(
        state.modals.top(),
        Some(Modal::Subsessions(s)) if matches!(
            s.mode,
            SubsessionsModalMode::PickProfile { action: ProfileAction::Create, .. }
        )
    ));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::OpenSessionInNewTab {
            target: SessionTarget::NewWithProfile {
                model: None,
                profile: "research".to_string(),
            },
        }]
    );

    // Re-open inspector; 'f' opens profile picker -> Enter forks with profile.
    let _ = run_slash(&mut state, "/dir");
    let _ = press(&mut state, ch('f'));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::ForkWithProfile {
            from_entry_id: None,
            profile: Some("research".to_string()),
        }]
    );
}

#[test]
fn promote_side_panel_opens_interactive_or_read_only_tab() {
    let snap = snapshot_with(vec![
        entry(
            "a1",
            Message::assistant(vec![ContentBlock::tool_call(
                "d1",
                "delegating",
                json!({"goal": "inspect"}),
            )]),
        ),
        entry(
            "r1",
            Message::tool_results(vec![ContentBlock::tool_result(
                "d1",
                Some("delegating".to_string()),
                vec![ContentBlock::text("subagent session: child-panel")],
                false,
            )]),
        ),
    ]);
    let mut state = state_with_subagent_renderers(&snap);

    // Open side panel via Alt+O, then promote via Alt+Shift+O -> Resume tab.
    let effects = press(&mut state, KeyStroke::alt('o'));
    assert!(matches!(
        effects.as_slice(),
        [Effect::LoadSubagentHistory { session_id, .. }] if session_id == "child-panel"
    ));
    let effects = press(&mut state, alt_shift_o());
    assert_eq!(
        effects,
        vec![Effect::OpenSessionInNewTab {
            target: SessionTarget::Resume("child-panel".to_string()),
        }]
    );
    assert!(state.side_panel.is_none());

    // When the child is Killed, promoting opens a read-only tab.
    state.handle_session_event(&event_params(
        SESSION,
        11,
        SessionEvent::SubsessionUpdated {
            descriptor: descriptor(
                "child-panel",
                SESSION,
                "panel",
                SubsessionState::Killed,
                SubsessionPhase::Finished,
                false,
            ),
        },
    ));
    let _ = press(&mut state, KeyStroke::alt('o'));
    let effects = press(&mut state, alt_shift_o());
    assert_eq!(
        effects,
        vec![Effect::OpenSessionInNewTab {
            target: SessionTarget::ReadOnly("child-panel".to_string()),
        }]
    );
    assert_eq!(
        Action::from_id("promote_side_panel"),
        Some(Action::PromoteSidePanel)
    );
}

#[test]
fn unified_mentions_typed_atom_dm_routing_and_non_collision() {
    let mut state = new_state();
    state.handle_session_event(&event_params(
        SESSION,
        11,
        SessionEvent::SubsessionUpdated {
            descriptor: descriptor(
                "child-w1",
                SESSION,
                "worker",
                SubsessionState::Running,
                SubsessionPhase::Running,
                true,
            ),
        },
    ));
    state.handle_session_event(&event_params(
        SESSION,
        12,
        SessionEvent::SubsessionUpdated {
            descriptor: descriptor(
                "child-w2",
                SESSION,
                "worker",
                SubsessionState::Idle,
                SubsessionPhase::Finished,
                true,
            ),
        },
    ));

    // Type `@wo` and populate trigger/list + files/search responses.
    type_text(&mut state, "@wo");
    state.apply_rpc(RpcOutcome::Triggers {
        session_id: SESSION.to_string(),
        query: Some("wo".to_string()),
        result: Ok(TriggerListResult {
            groups: vec![TriggerGroup {
                prefix: "@".to_string(),
                kind: TriggerKind::Subsession,
                title: "Subsessions".to_string(),
                items: vec![
                    TriggerItem {
                        id: "child-w1".to_string(),
                        label: "worker#1".to_string(),
                        insert_text: "@worker#1:".to_string(),
                        description: "running".to_string(),
                        kind: TriggerKind::Subsession,
                        group: None,
                        color: Some("accent".to_string()),
                        disambiguator: Some("#1".to_string()),
                    },
                    TriggerItem {
                        id: "child-w2".to_string(),
                        label: "worker#2".to_string(),
                        insert_text: "@worker#2:".to_string(),
                        description: "idle".to_string(),
                        kind: TriggerKind::Subsession,
                        group: None,
                        color: Some("success".to_string()),
                        disambiguator: Some("#2".to_string()),
                    },
                ],
            }],
        }),
    });
    for _ in 0..FILE_SEARCH_DEBOUNCE_TICKS {
        let _ = state.handle_tick();
    }
    if let Some(search_id) = state.file_search.active_search_id().map(str::to_string) {
        state.apply_rpc(RpcOutcome::FileSearch {
            search_id: search_id.clone(),
            query: "wo".to_string(),
            result: Ok(FileSearchResult {
                search_id,
                query: "wo".to_string(),
                matches: vec![FileSearchMatch {
                    path: "src/worker.rs".to_string(),
                    score: 10,
                    indices: vec![4, 5],
                }],
                truncated: false,
            }),
        });
    }

    let popup = frame_text(&mut state, 100, 24);
    assert!(popup.contains("Subsessions"), "{popup}");
    assert!(popup.contains("worker#1"), "{popup}");
    assert!(popup.contains("worker#2"), "{popup}");
    assert!(popup.contains("Files"), "{popup}");
    assert!(popup.contains("src/worker.rs"), "{popup}");

    // Move to worker#2 and accept -> inserts typed Atom::Mention!
    press(&mut state, key(KeyCode::Down));
    press(&mut state, key(KeyCode::Tab));
    assert!(matches!(
        state.composer.atoms().first(),
        Some(Atom::Mention { kind: TriggerKind::Subsession, id, .. }) if id == "child-w2"
    ));

    // Type message and submit -> routes DM directly to child-w2.
    type_text(&mut state, "check status");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::PromptTarget {
            session_id,
            content,
            behavior: StreamingBehavior::Steer,
            ..
        }] if session_id == "child-w2"
            && content == &[PromptContent::Text { text: "check status".to_string() }]
    ));

    // Ambiguous bare `@worker: hi` shows warning notice and keeps draft.
    type_text(&mut state, "@worker: hi");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(effects.is_empty());
    assert_eq!(state.composer.expanded_text(), "@worker: hi");
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|hint| hint.contains("@worker#1:") && hint.contains("@worker#2:"))
    );

    // Plain `@src/lib.rs:42 fix` does NOT collide with DM routing.
    state.composer.set_text("");
    type_text(&mut state, "@src/lib.rs:42 fix");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text { text: "@src/lib.rs:42 fix".to_string() }]
    ));
}

#[test]
fn quote_selection_inserts_markdown_block_in_fullscreen_and_warns_in_inline() {
    let snap = snapshot_with(vec![entry("u1", user_message("first line\nsecond line"))]);
    let mut state = state_with(&snap);
    let _ = compose(&mut state, Rect::new(0, 0, 80, 20), &Theme::dark());

    // Enter select mode, anchor with `v`, move down, and press `q` to quote.
    let _ = press(&mut state, key(KeyCode::F(2)));
    assert!(state.select_mode.is_active());
    let _ = press(&mut state, ch('v'));
    let _ = press(&mut state, key(KeyCode::Down));
    let _ = press(&mut state, key(KeyCode::End));
    let effects = press(&mut state, ch('q'));
    assert!(effects.is_empty());
    assert!(!state.select_mode.is_active());
    let quoted = state.composer.expanded_text();
    assert!(
        quoted.contains("> "),
        "expected markdown quote, got: {quoted:?}"
    );
    assert!(
        quoted.ends_with('\n'),
        "expected trailing newline, got: {quoted:?}"
    );

    // Inline mode preserves the fullscreen-only notice.
    state.terminal_mode = TerminalMode::Inline;
    let effects = press(&mut state, key(KeyCode::F(2)));
    assert!(effects.is_empty());
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|hint| hint.contains("fullscreen mode"))
    );
}

#[test]
fn child_session_event_rejects_mismatched_interaction_session_id_and_cross_child_overwrite() {
    let mut state = new_state();
    state.subsessions = vec![
        descriptor(
            "child-a",
            SESSION,
            "worker-a",
            SubsessionState::Running,
            SubsessionPhase::Running,
            true,
        ),
        descriptor(
            "child-b",
            SESSION,
            "worker-b",
            SubsessionState::Running,
            SubsessionPhase::Running,
            true,
        ),
    ];

    let mismatched = PendingInteraction::tool_approval(
        "apr-mismatch",
        "call-1",
        "write",
        json!({"path": "a.txt"}),
        None,
    )
    .with_session_id("child-b")
    .with_parent_session_id(SESSION);
    assert!(!state.handle_child_session_event(&SessionEventParams {
        session_id: "child-a".to_string(),
        log_epoch: 1,
        seq: 1,
        event_id: "ev-1".to_string(),
        timestamp: 1_000,
        execution: None,
        frame: None,
        event: SessionEvent::InteractionPending {
            interaction: mismatched,
        },
    }));
    assert_eq!(state.child_pending_approval_count(), 0);

    // A valid child-a approval cannot be overwritten by child-b reusing the same interaction id.
    let child_a = PendingInteraction::tool_approval(
        "apr-shared",
        "call-a",
        "write",
        json!({"path": "a.txt"}),
        None,
    )
    .with_session_id("child-a")
    .with_parent_session_id(SESSION);
    assert!(state.handle_child_session_event(&SessionEventParams {
        session_id: "child-a".to_string(),
        log_epoch: 1,
        seq: 2,
        event_id: "ev-2".to_string(),
        timestamp: 1_001,
        execution: None,
        frame: None,
        event: SessionEvent::InteractionPending {
            interaction: child_a,
        },
    }));

    let child_b = PendingInteraction::tool_approval(
        "apr-shared",
        "call-b",
        "write",
        json!({"path": "b.txt"}),
        None,
    )
    .with_session_id("child-b")
    .with_parent_session_id(SESSION);
    assert!(!state.handle_child_session_event(&SessionEventParams {
        session_id: "child-b".to_string(),
        log_epoch: 1,
        seq: 3,
        event_id: "ev-3".to_string(),
        timestamp: 1_002,
        execution: None,
        frame: None,
        event: SessionEvent::InteractionPending {
            interaction: child_b,
        },
    }));
    assert_eq!(state.child_pending_approvals_for("child-a"), 1);
    assert_eq!(state.child_pending_approvals_for("child-b"), 0);
}

#[test]
fn bottom_vertical_agent_strip_scrolls_and_switches_with_keys_and_mouse() {
    let mut state = state_with(&snapshot());
    for (idx, (id, label, sub_state)) in [
        ("child-1", "worker-1", SubsessionState::Running),
        ("child-2", "worker-2", SubsessionState::Idle),
        ("child-3", "worker-3", SubsessionState::Paused),
        ("child-4", "worker-4", SubsessionState::Running),
    ]
    .into_iter()
    .enumerate()
    {
        state.handle_session_event(&event_params(
            SESSION,
            11 + idx as u64,
            SessionEvent::SubsessionUpdated {
                descriptor: descriptor(
                    id,
                    SESSION,
                    label,
                    sub_state,
                    SubsessionPhase::Running,
                    false,
                ),
            },
        ));
    }
    assert!(state.agent_strip_visible());
    assert_eq!(state.agent_strip_entries().len(), 5);
    assert_eq!(state.agent_strip_rows(), 3);

    // Pressing Down in an empty composer focuses the bottom vertical strip.
    let _ = press(&mut state, key(KeyCode::Down));
    assert!(state.agent_strip.focused);
    assert_eq!(state.agent_strip.selected, 0);

    // Move down past the 3-row viewport and verify scrolling keeps selection visible.
    let _ = press(&mut state, key(KeyCode::Down));
    let _ = press(&mut state, key(KeyCode::Down));
    let _ = press(&mut state, key(KeyCode::Down));
    assert_eq!(state.agent_strip.selected, 3);
    assert_eq!(state.agent_strip.visible_range(5), (1, 4));
    let rendered = frame_text(&mut state, 100, 20);
    assert!(rendered.contains("worker-3"), "{rendered}");
    assert!(rendered.contains("▸"), "{rendered}");

    // Enter switches to the selected child session via OpenSessionInNewTab.
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::OpenSessionInNewTab {
            target: SessionTarget::Resume("child-3".to_string()),
        }]
    );
    assert!(!state.agent_strip.focused);

    // Esc exits strip focus cleanly when entered via F9.
    let _ = press(&mut state, key(KeyCode::F(9)));
    assert!(state.agent_strip.focused);
    let _ = press(&mut state, key(KeyCode::Esc));
    assert!(!state.agent_strip.focused);
}

#[test]
fn fullscreen_footer_sits_above_agent_strip_and_routes_bottom_clicks() {
    use loom_app_client::{UiDescriptor, UiSlot};
    use loom_tui::input::{MouseAction, MouseButton, MouseInput, TermInput};

    let mut snap = snapshot();
    snap.ui_descriptors = vec![UiDescriptor {
        extension: "ext".to_string(),
        id: "below".to_string(),
        slot: UiSlot::BelowEditor,
        text: "below".to_string(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: vec!["below-1".to_string(), "below-2".to_string()],
    }];
    let mut state = state_with(&snap);
    for (idx, (id, label)) in [("child-1", "worker-1"), ("child-2", "worker-2")]
        .into_iter()
        .enumerate()
    {
        state.handle_session_event(&event_params(
            SESSION,
            11 + idx as u64,
            SessionEvent::SubsessionUpdated {
                descriptor: descriptor(
                    id,
                    SESSION,
                    label,
                    SubsessionState::Running,
                    SubsessionPhase::Running,
                    true,
                ),
            },
        ));
    }

    let area = Rect::new(0, 0, 100, 24);
    let scene = compose(&mut state, area, &Theme::dark());
    let composer = scene.composer.expect("composer");
    let below = scene.below_editor.expect("below_editor");
    let footer = scene.footer.expect("footer");
    let strip = scene.agent_strip.expect("agent_strip");

    assert!(composer.area.bottom() <= below.area.y);
    assert_eq!(below.area.bottom(), footer.area.y);
    assert_eq!(footer.area.bottom(), strip.area.y);
    assert_eq!(strip.area.bottom(), area.bottom());
    assert_eq!(
        state.agent_strip.last_rect,
        Some((
            strip.area.x,
            strip.area.y,
            strip.area.width,
            strip.area.height
        ))
    );

    let click = |row: u16| {
        TermInput::Mouse(MouseInput {
            action: MouseAction::Down(MouseButton::Left),
            column: 4,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };

    // Clicking the footer row above agent_strip must not activate a subsession.
    let effects = state.handle_term(click(footer.area.y));
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::OpenSessionInNewTab { .. })),
        "unexpected click hit on footer row: {effects:?}"
    );

    // Clicking the bottom child row routes to child-2.
    let effects = state.handle_term(click(strip.area.y + 2));
    assert_eq!(
        effects,
        vec![Effect::OpenSessionInNewTab {
            target: SessionTarget::Resume("child-2".to_string()),
        }]
    );
}

#[test]
fn fullscreen_docked_modal_sits_above_footer_without_overlapping_agent_strip() {
    use loom_app_client::{UiDescriptor, UiSlot};
    use loom_tui::OverlayKind;
    use loom_tui::app::modal_for_interaction;

    let mut snap = snapshot();
    snap.ui_descriptors = vec![UiDescriptor {
        extension: "ext".to_string(),
        id: "below".to_string(),
        slot: UiSlot::BelowEditor,
        text: "below".to_string(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: vec!["below-1".to_string()],
    }];
    let mut state = state_with(&snap);
    for (idx, (id, label)) in [("child-1", "worker-1"), ("child-2", "worker-2")]
        .into_iter()
        .enumerate()
    {
        state.handle_session_event(&event_params(
            SESSION,
            11 + idx as u64,
            SessionEvent::SubsessionUpdated {
                descriptor: descriptor(
                    id,
                    SESSION,
                    label,
                    SubsessionState::Running,
                    SubsessionPhase::Running,
                    true,
                ),
            },
        ));
    }
    state.modals.push(modal_for_interaction(&approval("int-1")));

    let area = Rect::new(0, 0, 100, 24);
    let scene = compose(&mut state, area, &Theme::dark());
    assert!(scene.composer.is_none());
    assert!(scene.below_editor.is_none());
    let modal = scene.overlay(OverlayKind::Modal).expect("docked modal");
    let footer = scene.footer.as_ref().expect("footer");
    let strip = scene.agent_strip.as_ref().expect("agent_strip");
    assert_eq!(modal.area.bottom(), footer.area.y);
    assert_eq!(footer.area.bottom(), strip.area.y);
    assert_eq!(strip.area.bottom(), area.bottom());
}
