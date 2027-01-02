use crate::app_support;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::app_support::{ch, key, press, snapshot_with};
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    ActiveBackgroundWork, ContentBlock, InteractionKind, Message, PendingInteraction, Role,
    ServerCapabilities, SessionEvent, SessionEventParams, SessionLoadResult, SessionUsageSummary,
    Snapshot, SubsessionDescriptor, SubsessionPhase, SubsessionState, TaskDescriptor,
    TaskListResult, TaskReadOutputResult, TaskSendInputResult, TaskStopResult, methods,
};
use loom_tui::input::{MouseAction, MouseButton, MouseInput};
use loom_tui::{
    AppState, Effect, InspectorTab, KeyStroke, Modal, OpenedSession, RenderOptions, RpcOutcome,
    TermInput, Theme, TranscriptItem, TranscriptItemRenderer, TranscriptItemRendererRegistry,
    compose, render_frame,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use serde_json::json;

const SESSION: &str = "root-1";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("unix clock")
        .as_millis() as u64
}

fn caps_with_tasks(tasks: bool) -> ServerCapabilities {
    ServerCapabilities {
        tasks,
        methods: vec![
            methods::COMMAND_LIST.to_string(),
            methods::SESSION_LIST.to_string(),
            methods::TASK_LIST.to_string(),
            methods::TASK_READ_OUTPUT.to_string(),
            methods::TASK_STOP.to_string(),
            methods::TASK_SEND_INPUT.to_string(),
        ],
        ..ServerCapabilities::default()
    }
}

fn task(id: &str, label: &str, state: &str, interactive: bool) -> TaskDescriptor {
    TaskDescriptor {
        id: id.to_string(),
        kind: "process".to_string(),
        label: label.to_string(),
        state: state.to_string(),
        exit_code: None,
        error: None,
        timeout_kind: None,
        started_at_ms: Some(now_ms().saturating_sub(5_000)),
        ended_at_ms: None,
        duration_ms: None,
        interactive,
        artifact_ref: None,
    }
}

fn subsession(
    child_id: &str,
    parent_id: &str,
    label: &str,
    state: SubsessionState,
    depth: Option<usize>,
) -> SubsessionDescriptor {
    SubsessionDescriptor {
        child_session_id: child_id.to_string(),
        parent_session_id: parent_id.to_string(),
        root_session_id: None,
        label: label.to_string(),
        description: String::new(),
        state,
        pause_reason: None,
        phase: SubsessionPhase::Running,
        started_at_ms: Some(now_ms().saturating_sub(12_000)),
        ended_at_ms: None,
        duration_ms: None,
        model: Some("test-model".to_string()),
        color: Some("status".to_string()),
        tool_use_id: None,
        pending_approvals: 0,
        interactive: true,
        depth,
        usage: None,
        last_activity_at_ms: Some(now_ms()),
        current_activity: None,
        error: None,
    }
}

fn event_params(session_id: &str, seq: u64, event: SessionEvent) -> SessionEventParams {
    SessionEventParams {
        session_id: session_id.to_string(),
        log_epoch: 1,
        seq,
        event_id: format!("ev-{session_id}-{seq}"),
        timestamp: 0,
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

fn snapshot_with_tasks(session_id: &str, seq: u64, tasks: Vec<TaskDescriptor>) -> Snapshot {
    let mut snap = snapshot_with(Vec::new());
    snap.session_id = session_id.to_string();
    snap.seq = seq;
    snap.tasks = tasks;
    snap
}

fn child_approval(id: &str, child_id: &str, parent_id: &str) -> PendingInteraction {
    PendingInteraction {
        id: id.to_string(),
        kind: InteractionKind::ToolApproval {
            call_id: format!("call-{id}"),
            tool_name: "sample_tool".to_string(),
            arguments: json!({"target": "value"}),
            annotations: Default::default(),
            reason: None,
        },
        session_id: Some(child_id.to_string()),
        parent_session_id: Some(parent_id.to_string()),
        source_label: Some("worker".to_string()),
        invocation_id: None,
        operation_id: None,
        attempt: None,
        argument_digest: None,
        reason: None,
        approval_mode: loom_app_client::ApprovalMode::Standard,
        always_allow_unavailable_reason: None,
        execution_scope: None,
        execution_scope_label: None,
        suggestions: Vec::new(),
        scope_options: Vec::new(),
        remaining_timeout_ms: None,
    }
}

#[test]
fn tasks_seed_across_all_snapshot_paths_and_sort_running_first() {
    let done = {
        let mut t = task("t-done", "alpha-done", "exited", false);
        t.exit_code = Some(0);
        t.duration_ms = Some(1_200);
        t
    };
    let running = task("t-run", "zeta-run", "running", true);

    // 1. from_snapshot
    let mut state = AppState::from_snapshot(&snapshot_with_tasks(
        SESSION,
        1,
        vec![done.clone(), running.clone()],
    ));
    assert_eq!(state.tasks.len(), 2);
    assert_eq!(state.tasks[0].id, "t-run");
    assert_eq!(state.tasks[1].id, "t-done");

    // 2. apply_opened
    let opened_done = task("t-open-done", "beta-done", "failed", false);
    let opened_run = task("t-open-run", "omega-run", "running", false);
    let _ = state.apply_rpc(RpcOutcome::Opened(Ok(OpenedSession {
        session_id: "root-2".to_string(),
        snapshot: Box::new(snapshot_with_tasks(
            "root-2",
            2,
            vec![opened_done, opened_run],
        )),
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
        capabilities: caps_with_tasks(true),
        read_only: false,
    })));
    assert_eq!(state.tasks[0].id, "t-open-run");
    assert_eq!(state.tasks[1].id, "t-open-done");

    // 3. apply_resync
    let resync_run = task("t-resync-run", "run", "running", false);
    let _ = state.apply_rpc(RpcOutcome::Resynced {
        session_id: "root-2".to_string(),
        result: Ok(SessionLoadResult {
            snapshot: snapshot_with_tasks("root-2", 5, vec![done.clone(), resync_run]),
        }),
    });
    assert_eq!(state.tasks[0].id, "t-resync-run");
    assert_eq!(state.tasks[1].id, "t-done");

    // 4. apply_reloaded
    let reload_run = task("t-reload-run", "reload", "running", false);
    let _ = state.apply_rpc(RpcOutcome::Reloaded {
        session_id: "root-2".to_string(),
        result: Ok(SessionLoadResult {
            snapshot: snapshot_with_tasks("root-2", 8, vec![done, reload_run]),
        }),
    });
    assert_eq!(state.tasks[0].id, "t-reload-run");
    assert_eq!(state.tasks[1].id, "t-done");
}

#[test]
fn live_task_and_active_work_events_update_state_in_place() {
    let mut state = AppState::from_snapshot(&snapshot_with_tasks(SESSION, 1, Vec::new()));
    // Transient events carry the current durable sequence number (1).
    let _ = state.handle_session_event(&event_params(
        SESSION,
        1,
        SessionEvent::TaskUpdated {
            task: task("t-1", "job-1", "running", false),
        },
    ));
    assert_eq!(state.tasks.len(), 1);
    assert_eq!(state.tasks[0].state, "running");

    let mut finished = task("t-1", "job-1", "exited", false);
    finished.exit_code = Some(0);
    let _ = state.handle_session_event(&event_params(
        SESSION,
        1,
        SessionEvent::TaskUpdated { task: finished },
    ));
    assert_eq!(state.tasks.len(), 1);
    assert_eq!(state.tasks[0].state, "exited");
    assert_eq!(state.tasks[0].exit_code, Some(0));

    let work = ActiveBackgroundWork {
        background_tasks: 1,
        subagents: 2,
    };
    let _ = state.handle_session_event(&event_params(
        SESSION,
        1,
        SessionEvent::ActiveWorkUpdated { active_work: work },
    ));
    assert_eq!(state.active_work, Some(work));
}

#[test]
fn tasks_command_and_alt_k_respect_server_capability_and_drive_task_lifecycle() {
    let mut state = AppState::from_snapshot(&snapshot_with_tasks(SESSION, 1, Vec::new()));
    state.set_capabilities(caps_with_tasks(false));

    state.composer.set_text("/tasks");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(effects.is_empty());
    assert!(state.modals.is_empty());
    assert_eq!(
        state.status_hint.as_deref(),
        Some("background tasks not supported by server")
    );

    // Enable capability and open directly on Tasks tab via Alt+K.
    state.set_capabilities(caps_with_tasks(true));
    let mut timed_out = task("t-timeout", "slow-job", "timed_out", false);
    timed_out.timeout_kind = Some("idle".to_string());
    let mut failed = task("t-fail", "bad-job", "failed", false);
    failed.error = Some("broken pipe".to_string());
    let interactive_run = task("t-int", "repl-job", "running", true);
    state.tasks = vec![interactive_run.clone(), failed, timed_out];

    let effects = press(
        &mut state,
        KeyStroke::new(KeyCode::Char('k'), KeyModifiers::ALT),
    );
    assert!(effects.iter().any(|e| matches!(
        e,
        Effect::TaskList { session_id } if session_id == SESSION
    )));
    assert!(effects.iter().any(|e| matches!(
        e,
        Effect::TaskReadOutput { session_id, task_id, offset: None }
            if session_id == SESSION && task_id == "t-int"
    )));
    assert!(matches!(
        state.modals.top(),
        Some(Modal::Subsessions(m)) if m.active_tab == InspectorTab::Tasks
    ));

    // Provide list and output responses.
    let _ = state.apply_rpc(RpcOutcome::TaskList {
        session_id: SESSION.to_string(),
        result: Ok(TaskListResult {
            tasks: state.tasks.clone(),
        }),
    });
    let output_lines = (0..30)
        .map(|i| format!("line-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let _ = state.apply_rpc(RpcOutcome::TaskOutput {
        session_id: SESSION.to_string(),
        task_id: "t-int".to_string(),
        result: Ok(TaskReadOutputResult {
            task_id: "t-int".to_string(),
            chunk: output_lines,
            next_offset: 200,
            eof: false,
            truncated: false,
        }),
    });

    let rendered = frame_text(&mut state, 100, 24);
    assert!(rendered.contains("Tasks (3)"), "{rendered}");
    assert!(rendered.contains("[interactive]"), "{rendered}");
    assert!(rendered.contains("timeout:Idle"), "{rendered}");
    assert!(rendered.contains("broken pipe"), "{rendered}");
    assert!(rendered.contains("line-29"), "{rendered}");

    // Scroll output up from tail and verify earlier line appears.
    let _ = press(&mut state, key(KeyCode::PageUp));
    let _ = press(&mut state, key(KeyCode::PageUp));
    let _ = press(&mut state, key(KeyCode::Home));
    let scrolled = frame_text(&mut state, 100, 24);
    assert!(scrolled.contains("line-0"), "{scrolled}");

    // 'i' opens inline stdin editor on interactive running task; Enter sends input.
    let _ = press(&mut state, ch('i'));
    let _ = press(&mut state, ch('h'));
    let _ = press(&mut state, ch('i'));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::TaskSendInput {
            session_id: SESSION.to_string(),
            task_id: "t-int".to_string(),
            input: "hi\n".to_string(),
        }]
    );

    // Apply send result triggers output refresh.
    let effects = state.apply_rpc(RpcOutcome::TaskInputSent {
        session_id: SESSION.to_string(),
        task_id: "t-int".to_string(),
        result: Ok(TaskSendInputResult { accepted: true }),
    });
    assert!(matches!(
        effects.as_slice(),
        [Effect::TaskReadOutput { task_id, .. }] if task_id == "t-int"
    ));

    // 'x' stops the running task.
    let effects = press(&mut state, ch('x'));
    assert_eq!(
        effects,
        vec![Effect::TaskStop {
            session_id: SESSION.to_string(),
            task_id: "t-int".to_string(),
            reason: None,
        }]
    );
    let mut stopped = interactive_run;
    stopped.state = "cancelled".to_string();
    let _ = state.apply_rpc(RpcOutcome::TaskStopped {
        session_id: SESSION.to_string(),
        task_id: "t-int".to_string(),
        result: Ok(TaskStopResult {
            task: Some(stopped),
        }),
    });

    // 'r' refreshes task list.
    let effects = press(&mut state, ch('r'));
    assert_eq!(
        effects,
        vec![Effect::TaskList {
            session_id: SESSION.to_string(),
        }]
    );

    // Tab switches back to Agents tab.
    let _ = press(&mut state, key(KeyCode::Tab));
    assert!(matches!(
        state.modals.top(),
        Some(Modal::Subsessions(m)) if m.active_tab == InspectorTab::Agents
    ));
}

#[test]
fn nested_subagents_indent_with_usage_activity_error_stalled_and_actions() {
    let mut state = AppState::from_snapshot(&snapshot_with_tasks(SESSION, 1, Vec::new()));
    state.set_capabilities(caps_with_tasks(false));

    let mut parent = subsession(
        "child-1",
        SESSION,
        "parent-worker",
        SubsessionState::Running,
        Some(0),
    );
    parent.last_activity_at_ms = Some(now_ms().saturating_sub(120_000));
    parent.current_activity = Some("analyzing graph".to_string());
    parent.usage = Some(SessionUsageSummary {
        input_tokens: 1_200,
        output_tokens: 300,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
        reasoning_tokens: None,
        cost_usd: Some(0.02),
    });

    let mut grandchild = subsession(
        "grandchild-1",
        "child-1",
        "leaf-worker",
        SubsessionState::Paused,
        Some(1),
    );
    grandchild.error = Some("quota reached".to_string());

    let _ = state.handle_session_event(&event_params(
        SESSION,
        2,
        SessionEvent::SubsessionUpdated {
            descriptor: parent.clone(),
        },
    ));
    let _ = state.handle_session_event(&event_params(
        SESSION,
        3,
        SessionEvent::SubsessionUpdated {
            descriptor: grandchild.clone(),
        },
    ));

    // Grandchild must be tracked in subsessions and ordered under parent.
    assert_eq!(state.subsessions.len(), 2);
    let strip_entries = state.agent_strip_entries();
    assert_eq!(strip_entries.len(), 3);
    assert_eq!(strip_entries[1].session_id, "child-1");
    assert_eq!(strip_entries[1].depth, 0);
    assert_eq!(strip_entries[2].session_id, "grandchild-1");
    assert_eq!(strip_entries[2].depth, 1);

    let strip_rendered = frame_text(&mut state, 100, 20);
    assert!(strip_rendered.contains("stalled"), "{strip_rendered}");
    assert!(
        strip_rendered.contains("analyzing graph"),
        "{strip_rendered}"
    );
    assert!(strip_rendered.contains("└"), "{strip_rendered}");

    // Open inspector via F9? No, strip is visible so use open_subsessions_modal
    // via a server command. Actually set a server command with InspectSubsessions.
    state.set_commands(vec![loom_app_client::CommandInfo {
        name: "agents".to_string(),
        description: "Inspect agents".to_string(),
        kind: loom_app_client::CommandKind::Extension,
        source: None,
        argument_hint: None,
        output_action: loom_app_client::CommandOutputAction::Display,
        action: Some(loom_app_client::CommandAction::new(
            loom_app_client::CommandActionKind::InspectSubsessions,
        )),
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    }]);
    state.composer.set_text("/agents");
    let _ = press(&mut state, key(KeyCode::Enter));

    // Tasks tab must stay hidden when capabilities.tasks is false.
    let _ = press(&mut state, key(KeyCode::Tab));
    assert!(matches!(
        state.modals.top(),
        Some(Modal::Subsessions(m)) if m.active_tab == InspectorTab::Agents && !m.tasks_enabled
    ));

    let modal_text = frame_text(&mut state, 120, 24);
    assert!(modal_text.contains("stalled"), "{modal_text}");
    assert!(modal_text.contains("1.5k tok"), "{modal_text}");
    assert!(modal_text.contains("$0.02"), "{modal_text}");
    assert!(modal_text.contains("analyzing graph"), "{modal_text}");
    assert!(modal_text.contains("└"), "{modal_text}");

    // 'p' toggles side panel for selected child while keeping modal open.
    let effects = press(&mut state, ch('p'));
    assert!(matches!(
        effects.as_slice(),
        [Effect::LoadSubagentHistory { session_id, .. }] if session_id == "child-1"
    ));
    assert!(state.side_panel.is_some());
    assert!(matches!(state.modals.top(), Some(Modal::Subsessions(_))));

    // Move to grandchild (Paused): detail shows error, 'r' emits ContinueTarget, 'd' dismisses.
    let _ = press(&mut state, key(KeyCode::Down));
    let detail_text = frame_text(&mut state, 120, 24);
    assert!(detail_text.contains("quota reached"), "{detail_text}");
    let effects = press(&mut state, ch('r'));
    assert_eq!(
        effects,
        vec![Effect::ContinueTarget {
            session_id: "grandchild-1".to_string(),
            recovery_note: None,
        }]
    );
    let _ = press(&mut state, ch('d'));
    assert!(state.dismissed_subsessions.contains("grandchild-1"));
    assert_eq!(state.agent_strip_entries().len(), 2);
}

#[test]
fn agent_strip_dismiss_auto_restores_on_running_or_approval_and_supports_quick_keys() {
    let mut state = AppState::from_snapshot(&snapshot_with_tasks(SESSION, 1, Vec::new()));
    let finished = subsession(
        "child-fin",
        SESSION,
        "fin-worker",
        SubsessionState::Idle,
        Some(0),
    );
    let _ = state.handle_session_event(&event_params(
        SESSION,
        2,
        SessionEvent::SubsessionUpdated {
            descriptor: finished.clone(),
        },
    ));
    assert!(state.agent_strip_visible());

    // Focus strip, select finished child, dismiss with 'd'.
    let _ = press(&mut state, key(KeyCode::F(9)));
    let _ = press(&mut state, key(KeyCode::Down));
    let _ = press(&mut state, ch('d'));
    assert!(state.dismissed_subsessions.contains("child-fin"));
    assert!(!state.agent_strip_visible());

    // Transitioning back to Running auto-restores it.
    let mut running = finished.clone();
    running.state = SubsessionState::Running;
    let _ = state.handle_session_event(&event_params(
        SESSION,
        3,
        SessionEvent::SubsessionUpdated {
            descriptor: running,
        },
    ));
    assert!(!state.dismissed_subsessions.contains("child-fin"));
    assert!(state.agent_strip_visible());

    // Quick keys 'p' (side panel) and 'x' (cancel running).
    let _ = press(&mut state, key(KeyCode::F(9)));
    let _ = press(&mut state, key(KeyCode::Down));
    let effects = press(&mut state, ch('p'));
    assert!(matches!(
        effects.as_slice(),
        [Effect::LoadSubagentHistory { session_id, .. }] if session_id == "child-fin"
    ));
    let effects = press(&mut state, ch('x'));
    assert_eq!(
        effects,
        vec![Effect::CancelSession("child-fin".to_string())]
    );

    // Finish again, dismiss, then verify a new pending approval auto-restores it.
    let _ = state.handle_session_event(&event_params(
        SESSION,
        4,
        SessionEvent::SubsessionUpdated {
            descriptor: finished,
        },
    ));
    let _ = press(&mut state, ch('d'));
    assert!(state.dismissed_subsessions.contains("child-fin"));

    let approval = child_approval("apr-restore", "child-fin", SESSION);
    assert!(state.handle_child_session_event(&event_params(
        "child-fin",
        1,
        SessionEvent::InteractionPending {
            interaction: approval,
        },
    )));
    assert!(!state.dismissed_subsessions.contains("child-fin"));
    assert!(state.agent_strip_visible());
}

#[test]
fn child_approval_supports_panel_toggle_and_minimize_without_denying() {
    let mut state = AppState::from_snapshot(&snapshot_with_tasks(SESSION, 1, Vec::new()));
    let worker = subsession(
        "child-w",
        SESSION,
        "worker",
        SubsessionState::Running,
        Some(0),
    );
    let _ = state.handle_session_event(&event_params(
        SESSION,
        2,
        SessionEvent::SubsessionUpdated { descriptor: worker },
    ));

    let approval = child_approval("apr-1", "child-w", SESSION);
    assert!(state.handle_child_session_event(&event_params(
        "child-w",
        1,
        SessionEvent::InteractionPending {
            interaction: approval,
        },
    )));
    assert!(matches!(state.modals.top(), Some(Modal::Approval { .. })));

    let modal_rendered = frame_text(&mut state, 100, 24);
    assert!(modal_rendered.contains("p panel"), "{modal_rendered}");
    assert!(modal_rendered.contains("m minimize"), "{modal_rendered}");

    // 'p' toggles child's read-only side panel while keeping approval open.
    let effects = press(&mut state, ch('p'));
    assert!(matches!(
        effects.as_slice(),
        [Effect::LoadSubagentHistory { session_id, .. }] if session_id == "child-w"
    ));
    assert!(state.side_panel.is_some());
    assert!(matches!(state.modals.top(), Some(Modal::Approval { .. })));

    // 'm' minimizes without denying and keeps the approval pending.
    let effects = press(&mut state, ch('m'));
    assert!(effects.is_empty());
    assert!(state.modals.is_empty());
    assert_eq!(state.child_pending_approval_count(), 1);
    assert_eq!(
        state.status_hint.as_deref(),
        Some("approval minimized — press a in agent strip to review")
    );

    // Re-open via 'a' in AgentStrip.
    let _ = press(&mut state, key(KeyCode::F(9)));
    let _ = press(&mut state, key(KeyCode::Down));
    let effects = press(&mut state, ch('a'));
    assert!(effects.is_empty());
    assert!(matches!(
        state.modals.top(),
        Some(Modal::Approval { interaction, .. }) if interaction.id == "apr-1"
    ));
}

struct MultiLineCustomRenderer;

impl TranscriptItemRenderer for MultiLineCustomRenderer {
    fn classify(&self, message: &Message) -> Option<TranscriptItem> {
        if message.role != Role::User {
            return None;
        }
        let text = message.content.iter().find_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })?;
        let rest = text.strip_prefix("[report]\n")?;
        Some(TranscriptItem {
            custom_type: "report".to_string(),
            header: "report".to_string(),
            meta: vec!["source: worker".to_string()],
            text: rest.to_string(),
            child_session_id: None,
        })
    }
}

#[test]
fn multiline_custom_item_collapses_by_default_and_expands_via_ctrl_o_alt_e_and_click() {
    let mut snap = snapshot_with(vec![app_support::entry(
        "m1",
        Message::user("[report]\nfirst line\nsecond line\nthird line"),
    )]);
    snap.session_id = SESSION.to_string();
    let renderers =
        TranscriptItemRendererRegistry::new().with_renderer(Arc::new(MultiLineCustomRenderer));
    let mut state = AppState::from_snapshot_with_renderers(
        &snap,
        loom_tui::ToolRendererRegistry::new(),
        renderers,
    );
    state.options = RenderOptions::default();

    let collapsed = frame_text(&mut state, 100, 12);
    assert!(collapsed.contains("── report ──"), "{collapsed}");
    assert!(collapsed.contains("first line"), "{collapsed}");
    assert!(
        collapsed.contains("… (click or Ctrl+O to expand)"),
        "{collapsed}"
    );
    assert!(!collapsed.contains("second line"), "{collapsed}");

    // Global Ctrl+O expands it.
    let _ = press(
        &mut state,
        KeyStroke::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
    );
    let expanded = frame_text(&mut state, 100, 12);
    assert!(expanded.contains("second line"), "{expanded}");
    assert!(expanded.contains("third line"), "{expanded}");

    // Alt+E toggles the cell back to collapsed.
    let _ = press(
        &mut state,
        KeyStroke::new(KeyCode::Char('e'), KeyModifiers::ALT),
    );
    let toggled = frame_text(&mut state, 100, 12);
    assert!(!toggled.contains("second line"), "{toggled}");

    // Clicking the header row expands it back.
    let scene = compose(&mut state, Rect::new(0, 0, 100, 12), &Theme::dark());
    let header_row_idx = scene
        .transcript
        .rows
        .iter()
        .position(|row| {
            row.line
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
                .contains("── report ──")
        })
        .expect("header row");
    let click_y = scene.transcript.area.y + header_row_idx as u16;
    let _ = state.handle_term(TermInput::Mouse(MouseInput {
        action: MouseAction::Down(MouseButton::Left),
        column: 2,
        row: click_y,
        modifiers: KeyModifiers::NONE,
    }));
    let _ = state.handle_term(TermInput::Mouse(MouseInput {
        action: MouseAction::Up(MouseButton::Left),
        column: 2,
        row: click_y,
        modifiers: KeyModifiers::NONE,
    }));
    let clicked = frame_text(&mut state, 100, 12);
    assert!(clicked.contains("second line"), "{clicked}");
    assert!(clicked.contains("third line"), "{clicked}");
}
