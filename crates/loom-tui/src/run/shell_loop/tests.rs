use super::*;

#[test]
fn inline_resize_debounce_pushes_deadline_until_quiet() {
    let mut debounce = InlineResizeDebounce::default();
    assert_eq!(debounce.next_deadline(), None);
    assert_eq!(
        debounce.schedule(Duration::from_millis(10)),
        Duration::from_millis(70)
    );
    assert!(!debounce.take_due(Duration::from_millis(50)));
    assert_eq!(
        debounce.schedule(Duration::from_millis(50)),
        Duration::from_millis(110)
    );
    assert!(!debounce.take_due(Duration::from_millis(109)));
    assert!(debounce.take_due(Duration::from_millis(110)));
    assert!(!debounce.take_due(Duration::from_millis(200)));

    let resize = TermInput::Resize {
        width: 80,
        height: 24,
    };
    assert!(should_debounce_resize(TerminalMode::Inline, &resize));
    assert!(!should_debounce_resize(TerminalMode::Fullscreen, &resize));
    assert!(!should_debounce_resize(
        TerminalMode::Inline,
        &TermInput::FocusGained
    ));
}

#[test]
fn inline_reflow_clears_elapsed_deadline_while_streaming_and_fires_once_idle() {
    let mut reflow = InlineReflowState::default();
    reflow.note_resize(80, Duration::from_millis(0), true);
    assert_eq!(reflow.next_deadline(), None);

    // Resize during streaming arms debounce.
    reflow.note_resize(100, Duration::from_millis(10), true);
    let due = Duration::from_millis(10) + INLINE_REFLOW_DEBOUNCE;
    assert_eq!(reflow.next_deadline(), Some(due));
    assert!(!reflow.take_ready(due - Duration::from_millis(1), true));
    assert_eq!(reflow.next_deadline(), Some(due));

    // Debounce elapses while streaming: clears deadline to avoid busy-spin
    // while keeping reflow pending until streaming finishes.
    assert!(!reflow.take_ready(due, true));
    assert_eq!(reflow.next_deadline(), None);

    // Once streaming ends, reflow fires exactly once.
    assert!(reflow.take_ready(due + Duration::from_millis(500), false));
    assert!(!reflow.take_ready(due + Duration::from_millis(600), false));
}

#[test]
fn paste_burst_disabled_during_transcript_pager_and_select_mode() {
    use crate::app::AppState;
    use loom_app_client::{SessionInfo, SessionStatus, Snapshot};

    let mut state = AppState::from_snapshot(&Snapshot {
        session_id: "s1".to_string(),
        log_epoch: 1,
        seq: 0,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: SessionStatus::Idle,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info: SessionInfo::default(),
        messages: Vec::new(),
        history_cursor: None,
        pending_interactions: Vec::new(),
        pending_ui_prompt_count: 0,
        pending_extension_ui: Vec::new(),
        usage: None,
        extension_states: Vec::new(),
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    });
    assert!(should_use_paste_burst(&state));

    state.transcript_pager_active = true;
    assert!(!should_use_paste_burst(&state));
    state.transcript_pager_active = false;
    assert!(should_use_paste_burst(&state));

    state
        .transcript
        .push_notice("hello", crate::transcript::NoticeLevel::Dim);
    state
        .transcript
        .render_rows(80, 20, &Theme::dark(), state.render_options());
    state.terminal_mode = TerminalMode::Fullscreen;
    state.enter_select_mode();
    assert!(state.select_mode.is_active());
    assert!(!should_use_paste_burst(&state));
}

#[tokio::test]
async fn shutdown_signals_register_without_error() {
    let _signals = ShutdownSignals::register();
    #[cfg(unix)]
    {
        assert!(_signals.sigterm.is_some());
        assert!(_signals.sighup.is_some());
    }
}

#[test]
fn initial_commands_dispatch_in_order_without_touching_composer() {
    use crate::app::{AppState, Effect};
    use loom_app_client::{
        CommandInfo, CommandKind, CommandOutputAction, SessionInfo, SessionStatus, Snapshot,
    };

    let snapshot = Snapshot {
        session_id: "s1".to_string(),
        log_epoch: 1,
        seq: 0,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: SessionStatus::Idle,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info: SessionInfo::default(),
        messages: Vec::new(),
        history_cursor: None,
        pending_interactions: Vec::new(),
        pending_ui_prompt_count: 0,
        pending_extension_ui: Vec::new(),
        usage: None,
        extension_states: Vec::new(),
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    };
    let mut state = AppState::from_snapshot(&snapshot);
    state.set_commands(vec![
        CommandInfo {
            name: "alpha".to_string(),
            description: "first".to_string(),
            kind: CommandKind::Extension,
            source: None,
            argument_hint: None,
            output_action: CommandOutputAction::Display,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
            has_completions: false,
            keybinding_hint: None,
        },
        CommandInfo {
            name: "beta".to_string(),
            description: "second".to_string(),
            kind: CommandKind::Extension,
            source: None,
            argument_hint: None,
            output_action: CommandOutputAction::Display,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
            has_completions: false,
            keybinding_hint: None,
        },
    ]);

    let mut options = RunOptions::new(SessionTarget::New { model: None })
        .with_initial_commands(["/alpha", "beta arg1"]);
    assert_eq!(options.initial_commands, vec!["/alpha", "beta arg1"]);
    let taken = std::mem::take(&mut options.initial_commands);
    assert!(options.initial_commands.is_empty());

    let mut effects = Vec::new();
    for cmd in taken {
        effects.extend(state.submit_command(&cmd));
    }
    assert!(state.composer.expanded_text().is_empty());
    assert_eq!(effects.len(), 2);
    match &effects[0] {
        Effect::RunCommand { name, arguments } => {
            assert_eq!(name, "alpha");
            assert_eq!(arguments, "");
        }
        other => panic!("expected RunCommand for alpha, got {other:?}"),
    }
    match &effects[1] {
        Effect::RunCommand { name, arguments } => {
            assert_eq!(name, "beta");
            assert_eq!(arguments, "arg1");
        }
        other => panic!("expected RunCommand for beta, got {other:?}"),
    }
}

#[test]
fn tab_switch_syncs_transcript_pager_and_preserves_actual_state_on_error() {
    use crate::app::AppState;
    use crate::run::shell::{Shell, Tab};
    use loom_app_client::{SessionInfo, SessionStatus, Snapshot};
    use std::cell::Cell;
    use std::collections::VecDeque;

    let make_tab = |id: u64, pager: bool| {
        let mut state = AppState::from_snapshot(&Snapshot {
            session_id: format!("s-{id}"),
            log_epoch: 1,
            seq: 0,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: SessionInfo::default(),
            messages: Vec::new(),
            history_cursor: None,
            pending_interactions: Vec::new(),
            pending_ui_prompt_count: 0,
            pending_extension_ui: Vec::new(),
            usage: None,
            extension_states: Vec::new(),
            ui_descriptors: Vec::new(),
            ui_render_descriptors: Vec::new(),
            ui_resources: Vec::new(),
            themes: Vec::new(),
            queued_inputs: Vec::new(),
            diagnostics: Vec::new(),
        });
        state.transcript_pager_active = pager;
        Tab {
            id,
            connection_id: "c1".to_string(),
            state,
            unread: false,
            errored: false,
            disconnected: false,
            resubscribing: false,
            pending_switches: 0,
            buffered_events: Default::default(),
            copy_requests: VecDeque::new(),
        }
    };

    let mut shell = Shell::new(Vec::new(), vec![make_tab(1, true), make_tab(2, false)]);
    let session_pager = Cell::new(false);

    // Syncing active tab 1 enables pager.
    sync_transcript_pager_with(&mut shell, |active| {
        session_pager.set(active);
        Ok(())
    });
    assert!(session_pager.get());

    // Switching to tab 2 syncs pager to false.
    assert!(shell.next_tab());
    sync_transcript_pager_with(&mut shell, |active| {
        session_pager.set(active);
        Ok(())
    });
    assert!(!session_pager.get());

    // On I/O error disabling pager when switching back, tab state mirrors actual session state.
    assert!(shell.previous_tab());
    session_pager.set(true);
    shell.tabs[0].state.transcript_pager_active = false;
    sync_transcript_pager_with(&mut shell, |_| {
        Err((TuiError::terminal("write failed"), session_pager.get()))
    });
    assert!(
        shell.tabs[0].state.transcript_pager_active,
        "I/O error must reflect actual session pager state instead of forcing false"
    );
}

#[test]
fn reflow_returning_false_does_not_consume_pending_frame_draw() {
    let mut coalescer = FrameCoalescer::new(FRAME_INTERVAL);
    coalescer.request_immediate(Duration::from_millis(0));
    assert!(!should_consume_coalescer_after_reflow(false));
    assert!(coalescer.take_due(Duration::from_millis(0)));

    coalescer.request_immediate(Duration::from_millis(10));
    if should_consume_coalescer_after_reflow(true) {
        let _ = coalescer.take_due(Duration::from_millis(10));
    }
    assert!(!coalescer.take_due(Duration::from_millis(10)));
}

#[test]
fn inline_reflow_clears_and_suppresses_deadline_in_fullscreen_mode() {
    let mut reflow = InlineReflowState::default();
    reflow.note_resize(80, Duration::from_millis(0), true);
    reflow.note_resize(100, Duration::from_millis(10), true);
    assert!(reflow_deadline_for_mode(TerminalMode::Inline, &reflow).is_some());
    assert_eq!(
        reflow_deadline_for_mode(TerminalMode::Fullscreen, &reflow),
        None
    );

    reflow.clear();
    assert_eq!(reflow.next_deadline(), None);
    assert_eq!(
        reflow_deadline_for_mode(TerminalMode::Inline, &reflow),
        None
    );
    assert!(!reflow.take_ready(Duration::from_secs(10), false));
}
