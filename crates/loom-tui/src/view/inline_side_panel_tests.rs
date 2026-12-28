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

#[test]
fn scene_and_inline_place_capsule_after_toast() {
    use loom_app_client::{UiDescriptor, UiSlot};
    use ratatui::layout::Rect;

    let theme = Theme::dark();
    let mut state = state_with_panel();
    state.side_panel = None;
    state.read_only = true;
    state.set_ui_descriptors(
        &[
            UiDescriptor {
                extension: "ext".to_string(),
                id: "hdr".to_string(),
                slot: UiSlot::Header,
                text: "HEADER_SLOT".to_string(),
                title: None,
                detail: None,
                level: None,
                progress: None,
                custom_type: None,
                ephemeral: false,
                ttl_ms: None,
                lines: Vec::new(),
            },
            UiDescriptor {
                extension: "ext".to_string(),
                id: "tst".to_string(),
                slot: UiSlot::Toast,
                text: "TOAST_SLOT".to_string(),
                title: None,
                detail: None,
                level: None,
                progress: None,
                custom_type: None,
                ephemeral: false,
                ttl_ms: None,
                lines: Vec::new(),
            },
        ],
        &[],
    );
    let scene = super::compose(&mut state, Rect::new(0, 0, 80, 12), &theme);
    let header_y = scene.header.expect("header").area.y;
    let toast_y = scene.toast.expect("toast").area.y;
    let capsule_y = scene.capsule.expect("capsule").area.y;
    assert!(header_y < toast_y && toast_y < capsule_y);

    let live = compose_inline_live(&mut state, 0, false, 80, 12, &theme);
    let row_text = |y: u16| -> String {
        (0..80)
            .map(|x| live.buffer[(x, y)].symbol())
            .collect::<String>()
    };
    assert!(row_text(0).contains("HEADER_SLOT"), "{}", row_text(0));
    assert!(row_text(1).contains("TOAST_SLOT"), "{}", row_text(1));
    assert!(
        row_text(2).contains("read-only"),
        "expected capsule right after toast: {}",
        row_text(2)
    );
}
