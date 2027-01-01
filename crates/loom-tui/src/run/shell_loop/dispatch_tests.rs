use super::*;
use crate::app::{AppState, SettingId, SettingsModalState};
use crate::run::shell::{Shell, Tab};
use loom_app_client::{SessionInfo, SessionStatus, Snapshot};
use std::cell::Cell;
use std::collections::VecDeque;

fn test_shell() -> (Shell, u64) {
    let mut state = AppState::from_snapshot(&Snapshot {
        session_id: "s-mode".to_string(),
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
    state.terminal_mode = TerminalMode::Fullscreen;
    let tab = Tab {
        id: 1,
        connection_id: "c1".to_string(),
        state,
        unread: false,
        errored: false,
        disconnected: false,
        resubscribing: false,
        pending_switches: 0,
        buffered_events: Default::default(),
        copy_requests: VecDeque::new(),
    };
    let shell = Shell::new(Vec::new(), vec![tab]);
    let id = shell.tabs[0].id;
    (shell, id)
}

fn settings_display_value(state: &AppState) -> String {
    state
        .modals
        .iter()
        .find_map(|m| match m {
            Modal::Settings(s) => s
                .items
                .iter()
                .find(|i| i.id == SettingId::DisplayMode)
                .map(|i| i.value.clone()),
            _ => None,
        })
        .expect("settings modal present")
}

#[test]
fn settings_display_mode_switch_never_diverges_from_session_mode() {
    let (mut shell, tab_id) = test_shell();
    let session_mode = Cell::new(TerminalMode::Fullscreen);

    // Open /settings and toggle DisplayMode to inline.
    let settings_modal = SettingsModalState::from_app_state(&shell.tabs[0].state);
    shell.tabs[0]
        .state
        .modals
        .push(Modal::Settings(settings_modal));
    shell.tabs[0].state.scrollbar_timer_armed = true;
    shell.tabs[0].state.scrollbar_rect = Some(ratatui::layout::Rect::new(79, 0, 1, 10));
    shell.tabs[0].state.scrollbar_hover = true;
    shell.tabs[0].state.scrollbar_dragging = true;
    if let Some(Modal::Settings(modal)) = shell.tabs[0].state.modals.top_mut() {
        modal.cycle_selected(true);
    }
    let effects = shell.tabs[0].state.apply_pending_settings_changes();
    assert_eq!(effects, vec![Effect::SetTerminalMode(TerminalMode::Inline)]);
    // Before runner applies effect, AppState still matches session mode.
    assert_eq!(shell.tabs[0].state.terminal_mode, session_mode.get());
    assert!(!shell.tabs[0].state.take_preferences_dirty());

    // Allowed path: only Modal::Settings is open -> switch succeeds & clears scrollbar state.
    apply_terminal_mode_change_with(&mut shell, tab_id, TerminalMode::Inline, |target| {
        session_mode.set(target);
        Ok(session_mode.get())
    });
    assert_eq!(shell.tabs[0].state.terminal_mode, TerminalMode::Inline);
    assert_eq!(session_mode.get(), TerminalMode::Inline);
    assert_eq!(settings_display_value(&shell.tabs[0].state), "inline");
    assert!(shell.tabs[0].state.take_preferences_dirty());
    assert!(!shell.tabs[0].state.scrollbar_timer_armed);
    assert_eq!(shell.tabs[0].state.scrollbar_rect, None);
    assert!(!shell.tabs[0].state.scrollbar_hover);
    assert!(!shell.tabs[0].state.scrollbar_dragging);

    // Failure path: session.set_mode errors -> state & modal stay synced with session mode.
    if let Some(Modal::Settings(modal)) = shell.tabs[0].state.modals.top_mut() {
        modal.cycle_selected(true);
    }
    let _ = shell.tabs[0].state.apply_pending_settings_changes();
    apply_terminal_mode_change_with(&mut shell, tab_id, TerminalMode::Fullscreen, |_| {
        Err("tty busy".to_string())
    });
    assert_eq!(shell.tabs[0].state.terminal_mode, TerminalMode::Inline);
    assert_eq!(session_mode.get(), TerminalMode::Inline);
    assert_eq!(settings_display_value(&shell.tabs[0].state), "inline");
    assert!(!shell.tabs[0].state.take_preferences_dirty());

    // Blocked path: active turn blocks switch and reverts modal display value.
    shell.tabs[0].state.running = true;
    if let Some(Modal::Settings(modal)) = shell.tabs[0].state.modals.top_mut() {
        modal.cycle_selected(true);
    }
    let _ = shell.tabs[0].state.apply_pending_settings_changes();
    apply_terminal_mode_change_with(&mut shell, tab_id, TerminalMode::Fullscreen, |target| {
        session_mode.set(target);
        Ok(target)
    });
    assert_eq!(shell.tabs[0].state.terminal_mode, TerminalMode::Inline);
    assert_eq!(session_mode.get(), TerminalMode::Inline);
    assert_eq!(settings_display_value(&shell.tabs[0].state), "inline");
    assert!(!shell.tabs[0].state.take_preferences_dirty());

    // Blocked path: another modal stacked above Settings also blocks switch.
    shell.tabs[0].state.running = false;
    shell.tabs[0].state.modals.push(Modal::Info {
        title: "Notice".to_string(),
        body: "blocking modal".to_string(),
        scroll: 0,
    });
    apply_terminal_mode_change_with(&mut shell, tab_id, TerminalMode::Fullscreen, |target| {
        session_mode.set(target);
        Ok(target)
    });
    assert_eq!(shell.tabs[0].state.terminal_mode, TerminalMode::Inline);
    assert_eq!(session_mode.get(), TerminalMode::Inline);
    assert_eq!(settings_display_value(&shell.tabs[0].state), "inline");
}

#[test]
fn persist_prompt_history_round_trips_structured_dm_mentions() {
    struct RecordingHistory(std::sync::Mutex<Vec<crate::editor::HistoryEntry>>);
    impl crate::PromptHistoryStore for RecordingHistory {
        fn load(&self) -> Vec<crate::editor::HistoryEntry> {
            self.0.lock().unwrap().clone()
        }
        fn append(&self, entry: &crate::editor::HistoryEntry) {
            self.0.lock().unwrap().push(entry.clone());
        }
    }

    let (mut shell, _) = test_shell();
    let tab = &mut shell.tabs[0];
    tab.state
        .subsessions
        .push(loom_app_client::SubsessionDescriptor {
            child_session_id: "child-1".to_string(),
            parent_session_id: "s-mode".to_string(),
            root_session_id: Some("s-mode".to_string()),
            label: "worker".to_string(),
            description: String::new(),
            state: loom_app_client::SubsessionState::Running,
            pause_reason: None,
            phase: loom_app_client::SubsessionPhase::Running,
            started_at_ms: Some(1),
            ended_at_ms: None,
            duration_ms: None,
            model: None,
            color: None,
            tool_use_id: None,
            pending_approvals: 0,
            interactive: true,
            depth: Some(1),
            usage: None,
            last_activity_at_ms: None,
            current_activity: None,
            error: None,
        });
    tab.state.composer.replace_range_with_mention(
        0,
        0,
        crate::editor::MentionAtom {
            kind: loom_app_client::TriggerKind::Subsession,
            id: "child-1".to_string(),
            label: "worker".to_string(),
            insert_text: "@worker ".to_string(),
        },
    );
    tab.state.composer.insert_str("check logs");
    let effects = tab.state.try_route_dm_submit(false).expect("DM routed");
    let (prompt_id, content) = match effects.into_iter().next().expect("PromptTarget effect") {
        Effect::PromptTarget {
            prompt_id, content, ..
        } => (prompt_id, content),
        other => panic!("expected PromptTarget, got {other:?}"),
    };

    let store = RecordingHistory(std::sync::Mutex::new(Vec::new()));
    persist_prompt_history(tab, &store, prompt_id, &content);
    let saved = store.0.lock().unwrap();
    assert_eq!(saved.len(), 1);
    assert!(
        saved[0]
            .atoms
            .iter()
            .any(|atom| matches!(atom, crate::editor::Atom::Mention { id, .. } if id == "child-1")),
        "DM history entry must preserve Atom::Mention, got {:?}",
        saved[0].atoms
    );
}
