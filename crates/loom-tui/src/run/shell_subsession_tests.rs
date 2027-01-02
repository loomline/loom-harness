use std::collections::VecDeque;

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    AppClient, ClientConfig, ClientEvent, EventStream, InteractionResolution, PendingInteraction,
    SessionEvent, SessionEventParams, SessionInfo, SessionStatus, Snapshot, SubsessionDescriptor,
    SubsessionPhase, SubsessionState, connect_stream,
};
use serde_json::json;
use tokio::io::DuplexStream;

use crate::app::{AppState, Effect, Modal, OpenedSession, RpcOutcome};
use crate::input::{KeyStroke, TermInput};

use super::shell::{ConnectionRuntime, Shell, Tab};

async fn connect_client() -> (AppClient, EventStream, DuplexStream) {
    let (client_io, peer_io) = tokio::io::duplex(1024 * 1024);
    let (client, events) = connect_stream(client_io, ClientConfig::new("test-client", "0.4.0"))
        .await
        .expect("connect");
    (client, events, peer_io)
}

fn snapshot(session_id: &str, log_epoch: u64, seq: u64) -> Snapshot {
    Snapshot {
        session_id: session_id.to_string(),
        log_epoch,
        seq,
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
    }
}

fn runtime(id: &str, client: AppClient) -> ConnectionRuntime {
    ConnectionRuntime {
        id: id.to_string(),
        label: id.to_string(),
        workspace: Some(format!("/work/{id}")),
        client,
        connected: true,
        reconnect: None,
        reconnect_backoff: super::reconnect::ReconnectBackoff::default(),
        reconnecting: false,
        resubscribing: false,
        pending_resubscribes: 0,
        generation: 0,
    }
}

fn tab(id: u64, connection_id: &str, session_id: &str, log_epoch: u64, seq: u64) -> Tab {
    Tab {
        id,
        connection_id: connection_id.to_string(),
        state: AppState::from_snapshot(&snapshot(session_id, log_epoch, seq))
            .with_workspace(format!("/work/{connection_id}")),
        unread: false,
        errored: false,
        disconnected: false,
        resubscribing: false,
        pending_switches: 0,
        buffered_events: Default::default(),
        copy_requests: VecDeque::new(),
    }
}

fn params(session_id: &str, log_epoch: u64, seq: u64, event: SessionEvent) -> SessionEventParams {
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

fn descriptor(child_id: &str, parent_id: &str, label: &str) -> SubsessionDescriptor {
    SubsessionDescriptor {
        child_session_id: child_id.to_string(),
        parent_session_id: parent_id.to_string(),
        root_session_id: None,
        label: label.to_string(),
        description: format!("Task for {label}"),
        state: SubsessionState::Running,
        pause_reason: None,
        phase: SubsessionPhase::Running,
        started_at_ms: Some(1_000),
        ended_at_ms: None,
        duration_ms: None,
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

fn child_approval(id: &str, child_id: &str, parent_id: &str, label: &str) -> PendingInteraction {
    PendingInteraction::tool_approval(id, "call-1", "shell", json!({"cmd": "ls"}), None)
        .with_session_id(child_id)
        .with_parent_session_id(parent_id)
        .with_source_label(label)
}

fn alt_a() -> KeyStroke {
    KeyStroke::new(KeyCode::Char('a'), KeyModifiers::ALT)
}

#[tokio::test]
async fn child_envelope_approvals_route_to_parent_without_disturbing_parent_cursor() {
    let (client, _events, _peer) = connect_client().await;
    let parent_tab = tab(1, "conn-a", "parent-1", 1, 10);
    let mut shell = Shell::new(vec![runtime("conn-a", client)], vec![parent_tab]);

    // Child approval arrives with the child's own envelope, epoch, and seq
    // before any SubsessionUpdated descriptor has reached the parent.
    let pending = ClientEvent::Session(params(
        "child-a",
        99,
        7,
        SessionEvent::InteractionPending {
            interaction: child_approval("apr-1", "child-a", "parent-1", "alpha"),
        },
    ));
    let routed = shell.handle_connection_event("conn-a", pending);
    assert!(routed.changed);
    assert!(
        routed.effects.is_empty(),
        "child approval must not request resync on parent: {}",
        routed.effects.len()
    );
    let parent = &mut shell.tabs[0].state;
    assert!(
        matches!(
            parent.modals.top(),
            Some(Modal::Approval { interaction, .. }) if interaction.id == "apr-1"
        ),
        "child approval must immediately open Modal::Approval"
    );
    assert_eq!(parent.child_pending_approval_count(), 1);
    assert_eq!(
        parent.cursor.as_ref().map(|c| (c.log_epoch, c.seq)),
        Some((1, 10))
    );

    // Parent-envelope SubsessionUpdated advances the parent cursor cleanly and
    // preserves the pending approval count.
    let updated = ClientEvent::Session(params(
        "parent-1",
        1,
        11,
        SessionEvent::SubsessionUpdated {
            descriptor: descriptor("child-a", "parent-1", "alpha"),
        },
    ));
    let routed = shell.handle_connection_event("conn-a", updated);
    assert!(routed.changed);
    assert!(routed.effects.is_empty());
    let parent = &mut shell.tabs[0].state;
    assert_eq!(
        parent.cursor.as_ref().map(|c| (c.log_epoch, c.seq)),
        Some((1, 11))
    );
    assert_eq!(parent.subsessions.len(), 1);
    assert_eq!(parent.subsessions[0].pending_approvals, 1);

    // Alt+A keeps focus on the pending approval modal without duplicating it.
    let _ = parent.handle_term(TermInput::Key(alt_a()));
    assert!(matches!(
        parent.modals.top(),
        Some(Modal::Approval { interaction, .. }) if interaction.id == "apr-1"
    ));

    // Child-envelope InteractionResolved clears pending count, descriptor badge,
    // and open modal without touching the parent cursor.
    let resolved = ClientEvent::Session(params(
        "child-a",
        99,
        8,
        SessionEvent::InteractionResolved {
            interaction_id: "apr-1".to_string(),
            resolution: InteractionResolution::approved(),
        },
    ));
    let routed = shell.handle_connection_event("conn-a", resolved);
    assert!(routed.changed);
    assert!(routed.effects.is_empty());
    let parent = &shell.tabs[0].state;
    assert_eq!(parent.child_pending_approval_count(), 0);
    assert_eq!(parent.subsessions[0].pending_approvals, 0);
    assert!(parent.modals.is_empty());
    assert_eq!(
        parent.cursor.as_ref().map(|c| (c.log_epoch, c.seq)),
        Some((1, 11))
    );
}

#[tokio::test]
async fn child_envelope_approvals_update_both_open_child_and_parent_tabs() {
    let (client, _events, _peer) = connect_client().await;
    let parent_tab = tab(1, "conn-a", "parent-1", 1, 5);
    let child_tab = tab(2, "conn-a", "child-a", 4, 2);
    let mut shell = Shell::new(vec![runtime("conn-a", client)], vec![parent_tab, child_tab]);

    // Pending approval arrives with child-a's envelope, epoch, and seq.
    let routed = shell.handle_connection_event(
        "conn-a",
        ClientEvent::Session(params(
            "child-a",
            4,
            3,
            SessionEvent::InteractionPending {
                interaction: child_approval("apr-both", "child-a", "parent-1", "alpha"),
            },
        )),
    );
    assert!(routed.changed);
    assert!(
        routed
            .effects
            .iter()
            .flat_map(|t| &t.effects)
            .all(|e| !matches!(e, Effect::ResyncTranscript)),
        "matching epochs must not resync: {:?}",
        routed.effects.len()
    );
    assert_eq!(shell.tabs[0].state.child_pending_approval_count(), 1);
    assert!(matches!(
        shell.tabs[0].state.modals.top(),
        Some(Modal::Approval { interaction, .. }) if interaction.id == "apr-both"
    ));
    assert!(matches!(
        shell.tabs[1].state.modals.top(),
        Some(Modal::Approval { interaction, .. }) if interaction.id == "apr-both"
    ));
    assert!(shell.tabs[1].unread, "background child tab becomes unread");
    assert_eq!(
        shell.tabs[0]
            .state
            .cursor
            .as_ref()
            .map(|c| (c.log_epoch, c.seq)),
        Some((1, 5))
    );
    assert_eq!(
        shell.tabs[1]
            .state
            .cursor
            .as_ref()
            .map(|c| (c.log_epoch, c.seq)),
        Some((4, 3))
    );

    // Resolving clears pending state on both tabs.
    let routed = shell.handle_connection_event(
        "conn-a",
        ClientEvent::Session(params(
            "child-a",
            4,
            4,
            SessionEvent::InteractionResolved {
                interaction_id: "apr-both".to_string(),
                resolution: InteractionResolution::approved(),
            },
        )),
    );
    assert!(routed.changed);
    assert_eq!(shell.tabs[0].state.child_pending_approval_count(), 0);
    assert!(shell.tabs[1].state.modals.is_empty());
    assert_eq!(
        shell.tabs[0]
            .state
            .cursor
            .as_ref()
            .map(|c| (c.log_epoch, c.seq)),
        Some((1, 5))
    );
    assert_eq!(
        shell.tabs[1]
            .state
            .cursor
            .as_ref()
            .map(|c| (c.log_epoch, c.seq)),
        Some((4, 4))
    );
}

#[tokio::test]
async fn child_approval_fallback_routes_by_known_subsessions_and_ignores_unrelated() {
    let (client, _events, _peer) = connect_client().await;
    let mut parent_tab = tab(1, "conn-a", "parent-1", 1, 1);
    parent_tab
        .state
        .subsessions
        .push(descriptor("child-known", "parent-1", "known"));
    let other_tab = tab(2, "conn-a", "other-parent", 2, 1);
    let mut shell = Shell::new(vec![runtime("conn-a", client)], vec![parent_tab, other_tab]);

    // Omit session_id and parent_session_id on PendingInteraction; parent tab
    // still owns it via its subsessions list, and normalizes both ids so
    // resolution targets the child and Always allow stays hidden.
    let bare = PendingInteraction::tool_approval("apr-bare", "call-2", "shell", json!({}), None);
    let routed = shell.handle_connection_event(
        "conn-a",
        ClientEvent::Session(params(
            "child-known",
            77,
            1,
            SessionEvent::InteractionPending { interaction: bare },
        )),
    );
    assert!(routed.changed);
    assert_eq!(shell.tabs[0].state.child_pending_approval_count(), 1);
    let stored = shell.tabs[0]
        .state
        .child_pending_approvals
        .get("apr-bare")
        .expect("normalized approval");
    assert_eq!(stored.session_id.as_deref(), Some("child-known"));
    assert_eq!(stored.parent_session_id.as_deref(), Some("parent-1"));
    assert_eq!(shell.tabs[1].state.child_pending_approval_count(), 0);

    // An InteractionResolved from a different child id must not clear apr-bare.
    let routed = shell.handle_connection_event(
        "conn-a",
        ClientEvent::Session(params(
            "child-impostor",
            88,
            1,
            SessionEvent::InteractionResolved {
                interaction_id: "apr-bare".to_string(),
                resolution: InteractionResolution::approved(),
            },
        )),
    );
    assert!(!routed.changed);
    assert_eq!(shell.tabs[0].state.child_pending_approval_count(), 1);

    // Unrelated child approval with no matching parent is dropped.
    let routed = shell.handle_connection_event(
        "conn-a",
        ClientEvent::Session(params(
            "stranger",
            99,
            1,
            SessionEvent::InteractionPending {
                interaction: child_approval("apr-stranger", "stranger", "missing-parent", "x"),
            },
        )),
    );
    assert!(!routed.changed);
    assert_eq!(shell.tabs[0].state.child_pending_approval_count(), 1);
    assert_eq!(shell.tabs[1].state.child_pending_approval_count(), 0);
}

#[tokio::test]
async fn child_approval_buffers_during_parent_switch_and_applies_on_settle() {
    let (client, _events, _peer) = connect_client().await;
    let mut parent_tab = tab(1, "conn-a", "loading", 1, 0);
    parent_tab.pending_switches = 1;
    let mut shell = Shell::new(vec![runtime("conn-a", client)], vec![parent_tab]);

    let routed = shell.handle_connection_event(
        "conn-a",
        ClientEvent::Session(params(
            "child-a",
            50,
            2,
            SessionEvent::InteractionPending {
                interaction: child_approval("apr-buf", "child-a", "parent-1", "alpha"),
            },
        )),
    );
    assert!(!routed.changed);
    assert_eq!(shell.tabs[0].state.child_pending_approval_count(), 0);

    let applied = shell
        .apply_tab_rpc(
            1,
            RpcOutcome::Opened(Ok(OpenedSession {
                session_id: "parent-1".to_string(),
                snapshot: Box::new(snapshot("parent-1", 3, 5)),
                commands: Vec::new(),
                command_diagnostics: Vec::new(),
                models: Vec::new(),
                capabilities: Default::default(),
                read_only: false,
            })),
        )
        .expect("applied");
    assert!(applied.effects.is_empty());
    assert_eq!(shell.tabs[0].state.child_pending_approval_count(), 1);
    assert_eq!(
        shell.tabs[0]
            .state
            .cursor
            .as_ref()
            .map(|c| (c.log_epoch, c.seq)),
        Some((3, 5))
    );
}
