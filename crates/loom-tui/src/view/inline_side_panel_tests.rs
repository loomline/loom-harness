use loom_app_client::Message;
use loom_app_client::{Snapshot, SnapshotMessage};

use super::inline::compose_inline_live;
use crate::app::{AppState, SidePanelStatus, SubagentSidePanel};
use crate::{Theme, Transcript};

fn state_with_panel() -> AppState {
    let snapshot = Snapshot {
        session_id: "parent".to_string(),
        log_epoch: 1,
        seq: 1,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: loom_app_client::SessionStatus::Idle,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info: loom_app_client::SessionInfo::default(),
        messages: vec![SnapshotMessage {
            entry_id: None,
            message: Message::user("parent inline marker"),
        }],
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
    let mut state = AppState::from_snapshot(&snapshot).with_workspace("/work");
    state.side_panel = Some(SubagentSidePanel {
        session_id: "child-inline".to_string(),
        status: SidePanelStatus::Ready,
        transcript: Transcript::from_snapshot_messages(&[SnapshotMessage {
            entry_id: None,
            message: Message::assistant_text("child inline output"),
        }]),
        applied_seq: None,
        buffered_events: Vec::new(),
        load_id: 0,
    });
    state
}

fn live_text(state: &mut AppState, width: u16, height: u16) -> String {
    let live = compose_inline_live(state, 0, false, width, height, &Theme::dark());
    (0..live.height)
        .map(|y| {
            (0..width)
                .map(|x| live.buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn inline_live_renders_split_side_panel_when_wide_enough() {
    let mut state = state_with_panel();
    let text = live_text(&mut state, 100, 20);
    assert!(text.contains("parent inline marker"), "{text}");
    assert!(text.contains("session child-inline"), "{text}");
    assert!(text.contains("esc close"), "{text}");
    assert!(text.contains("child inline output"), "{text}");
    assert!(text.contains('│'), "{text}");
}

#[test]
fn inline_live_hides_side_panel_on_narrow_viewport_but_keeps_state() {
    let mut state = state_with_panel();
    let text = live_text(&mut state, 60, 20);
    assert!(text.contains("parent inline marker"), "{text}");
    assert!(!text.contains("session child-inline"), "{text}");
    assert!(!text.contains("child inline output"), "{text}");
    assert!(state.side_panel.is_some());
}
