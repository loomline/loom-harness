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

fn subsession_desc(child_id: &str, label: &str) -> loom_app_client::SubsessionDescriptor {
    loom_app_client::SubsessionDescriptor {
        child_session_id: child_id.to_string(),
        parent_session_id: "parent".to_string(),
        root_session_id: None,
        label: label.to_string(),
        description: format!("task {label}"),
        state: loom_app_client::SubsessionState::Running,
        pause_reason: None,
        phase: loom_app_client::SubsessionPhase::Running,
        started_at_ms: Some(1_000),
        ended_at_ms: None,
        duration_ms: Some(2_000),
        model: None,
        color: None,
        tool_use_id: None,
        pending_approvals: 0,
        interactive: true,
        depth: None,
        usage: None,
        last_activity_at_ms: None,
        current_activity: None,
        error: None,
    }
}

#[test]
fn inline_live_places_footer_above_agent_strip_and_keeps_search_cursor_on_footer() {
    use loom_app_client::{UiDescriptor, UiSlot};

    let theme = Theme::dark();
    let mut state = state_with_panel();
    state.side_panel = None;
    state.subsessions = vec![
        subsession_desc("child-1", "worker-alpha"),
        subsession_desc("child-2", "worker-beta"),
    ];
    state.set_ui_descriptors(
        &[UiDescriptor {
            extension: "ext".to_string(),
            id: "below".to_string(),
            slot: UiSlot::BelowEditor,
            text: "BELOW_WIDGET".to_string(),
            title: None,
            detail: None,
            level: None,
            progress: None,
            custom_type: None,
            ephemeral: false,
            ttl_ms: None,
            lines: vec!["BELOW_LINE_1".to_string(), "BELOW_LINE_2".to_string()],
        }],
        &[],
    );
    state.search.open();
    state.search.push_str("needle");

    let live = compose_inline_live(&mut state, 0, false, 80, 20, &theme);
    let rows: Vec<String> = (0..live.height)
        .map(|y| {
            (0..80)
                .map(|x| live.buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();

    let below1_y = rows
        .iter()
        .position(|r| r.contains("BELOW_LINE_1"))
        .expect("below line 1");
    let below2_y = rows
        .iter()
        .position(|r| r.contains("BELOW_LINE_2"))
        .expect("below line 2");
    let footer_y = rows
        .iter()
        .position(|r| r.contains("find: needle"))
        .expect("footer search row");
    let main_strip_y = rows
        .iter()
        .position(|r| r.contains("● main"))
        .expect("main strip row");
    let child1_y = rows
        .iter()
        .position(|r| r.contains("worker-alpha"))
        .expect("child 1 strip row");
    let child2_y = rows
        .iter()
        .position(|r| r.contains("worker-beta"))
        .expect("child 2 strip row");

    assert_eq!(below2_y, below1_y + 1);
    assert_eq!(footer_y, below2_y + 1, "below_editor must sit above footer");
    assert_eq!(
        main_strip_y,
        footer_y + 1,
        "footer must sit directly above agent_strip with no separator"
    );
    assert_eq!(child1_y, main_strip_y + 1);
    assert_eq!(child2_y, child1_y + 1);
    assert_eq!(child2_y + 1, live.height as usize);
    assert_eq!(
        state.agent_strip.last_rect,
        Some((0, main_strip_y as u16, 80, 3))
    );
    let cursor = live.cursor.expect("search cursor");
    assert_eq!(cursor.y, footer_y as u16);

    // Tiny inline height prioritizes footer over agent_strip.
    let tiny = compose_inline_live(&mut state, 0, false, 80, 1, &theme);
    assert_eq!(tiny.height, 1);
    let tiny_row: String = (0..80).map(|x| tiny.buffer[(x, 0)].symbol()).collect();
    assert!(tiny_row.contains("find: needle"), "{tiny_row}");
    assert_eq!(state.agent_strip.last_rect, None);
}

#[test]
fn inline_live_docked_modal_sits_above_footer_and_agent_strip() {
    use crate::app::modal_for_interaction;
    use loom_app_client::{PendingInteraction, UiDescriptor, UiSlot};
    use serde_json::json;

    let theme = Theme::dark();
    let mut state = state_with_panel();
    state.side_panel = None;
    state.subsessions = vec![
        subsession_desc("child-1", "worker-alpha"),
        subsession_desc("child-2", "worker-beta"),
    ];
    state.set_ui_descriptors(
        &[UiDescriptor {
            extension: "ext".to_string(),
            id: "below".to_string(),
            slot: UiSlot::BelowEditor,
            text: "BELOW_HIDDEN".to_string(),
            title: None,
            detail: None,
            level: None,
            progress: None,
            custom_type: None,
            ephemeral: false,
            ttl_ms: None,
            lines: vec!["BELOW_HIDDEN".to_string()],
        }],
        &[],
    );
    let interaction = PendingInteraction::tool_approval(
        "i-dock",
        "c-dock",
        "shell",
        json!({"cmd": "echo hi"}),
        None,
    );
    state.modals.push(modal_for_interaction(&interaction));

    let live = compose_inline_live(&mut state, 0, false, 80, 24, &theme);
    let rows: Vec<String> = (0..live.height)
        .map(|y| {
            (0..80)
                .map(|x| live.buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    let text = rows.join("\n");
    assert!(!text.contains("BELOW_HIDDEN"), "{text}");

    let modal_bottom_y = rows
        .iter()
        .rposition(|r| r.contains('└') || r.contains('┘'))
        .expect("modal bottom border");
    let main_strip_y = rows
        .iter()
        .position(|r| r.contains("● main"))
        .expect("main strip row");
    let child2_y = rows
        .iter()
        .position(|r| r.contains("worker-beta"))
        .expect("child 2 strip row");

    // Modal bottom border must end above the 1-row footer, which sits above agent_strip.
    let footer_y = main_strip_y - 1;
    assert_eq!(modal_bottom_y + 1, footer_y, "{text}");
    assert_eq!(child2_y, main_strip_y + 2, "{text}");
    assert_eq!(child2_y + 1, live.height as usize, "{text}");
    assert!(
        !rows[footer_y].contains("worker-alpha") && !rows[footer_y].contains("● main"),
        "footer row overwritten: {:?}",
        rows[footer_y]
    );
}

#[test]
fn inline_live_places_history_search_cursor_on_footer_above_agent_strip() {
    use loom_app_client::{UiDescriptor, UiSlot};

    let theme = Theme::dark();
    let mut state = state_with_panel();
    state.side_panel = None;
    state.subsessions = vec![subsession_desc("child-1", "worker-alpha")];
    state.set_ui_descriptors(
        &[UiDescriptor {
            extension: "ext".to_string(),
            id: "below".to_string(),
            slot: UiSlot::BelowEditor,
            text: "BELOW_WIDGET".to_string(),
            title: None,
            detail: None,
            level: None,
            progress: None,
            custom_type: None,
            ephemeral: false,
            ttl_ms: None,
            lines: vec!["BELOW_LINE".to_string()],
        }],
        &[],
    );
    state.composer.push_history("first alpha build");
    state.composer.push_history("second beta build");
    let _ = state.open_history_search();
    assert!(state.history_search.is_active());

    let live = compose_inline_live(&mut state, 0, false, 80, 20, &theme);
    let rows: Vec<String> = (0..live.height)
        .map(|y| {
            (0..80)
                .map(|x| live.buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    let footer_y = rows
        .iter()
        .position(|r| r.contains("reverse-i-search:"))
        .expect("history search footer row");
    assert!(rows[footer_y + 1].contains("● main"), "{rows:#?}");
    let cursor = live.cursor.expect("history search cursor");
    assert_eq!(cursor.y, footer_y as u16);
    assert_eq!(cursor.x, "reverse-i-search: ".len() as u16);
}
