//! Regression tests for Batch 2 TUI invariants:
//! - stale snapshot handling on `Refreshed` and `running`/`status` sync
//! - cross-session filtering on `Models`, `Mutation`, `Fork`, `Resolved`
//! - Esc & Ctrl+C cancellation during `Activity::Compacting`
//! - mid-stream `ToolStatus::Running` finalization on cancel/error/`AgentEnd`
//! - preserving child approvals & extension UI across same-session resync/reload

use crate::app_support::{SESSION, event, model, snapshot, test_capabilities};
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    AgentEndReason, ClientEvent, ExtensionUiShowParams, Message, MessageDelta, ModelListResult,
    PendingInteraction, Role, SessionEvent, SessionForkResult, SessionLoadResult, SessionStatus,
    StopReason, UiDocument, UiNode,
};
use loom_tui::app::{Activity, AppState, Effect, RpcOutcome};
use loom_tui::input::{KeyStroke, TermInput};
use loom_tui::tool::ToolStatus;
use loom_tui::transcript::CellKind;
use serde_json::json;

fn pending_approval_fixture(id: &str, session_id: &str, parent_id: &str) -> PendingInteraction {
    PendingInteraction::tool_approval(
        id,
        "tc-1",
        "shell",
        json!({"command": "echo ok"}),
        Some("echo".to_string()),
    )
    .with_session_id(session_id)
    .with_parent_session_id(parent_id)
}

fn state_ready() -> AppState {
    let mut state = AppState::from_snapshot(&snapshot());
    state.set_capabilities(test_capabilities());
    state
}

#[test]
fn refreshed_ignores_stale_snapshot_and_syncs_running_with_status() {
    let mut state = state_ready();
    state.running = true;
    state.activity = Activity::Working;

    // Stale snapshot (seq 5 < cursor seq 10) is ignored.
    let mut stale = snapshot();
    stale.seq = 5;
    stale.status = SessionStatus::Idle;
    state.apply_rpc(RpcOutcome::Refreshed {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult { snapshot: stale }),
    });
    assert!(state.running);
    assert_eq!(state.status, SessionStatus::Idle);

    // Fresh snapshot with Idle clears running and activity.
    let mut fresh = snapshot();
    fresh.seq = 12;
    fresh.status = SessionStatus::Idle;
    state.apply_rpc(RpcOutcome::Refreshed {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult { snapshot: fresh }),
    });
    assert!(!state.running);
    assert_eq!(state.activity, Activity::Idle);
}

#[test]
fn stale_cross_session_models_mutation_fork_and_resolved_are_ignored() {
    let mut state = state_ready();
    state.apply_rpc(RpcOutcome::Models {
        session_id: "other".to_string(),
        result: Ok(ModelListResult {
            models: vec![model("foreign", "p")],
        }),
    });
    assert!(state.models.is_empty());

    let effects = state.apply_rpc(RpcOutcome::Mutation {
        session_id: "other".to_string(),
        label: "set model",
        result: Err(loom_app_client::ClientError::Transport("boom".to_string())),
    });
    assert!(effects.is_empty());
    assert!(state.transcript.cells().is_empty());

    let fork_effects = state.apply_rpc(RpcOutcome::Fork {
        session_id: "other".to_string(),
        result: Ok(SessionForkResult {
            session_id: "forked".to_string(),
            leaf: None,
        }),
    });
    assert!(fork_effects.is_empty());

    let resolved_effects = state.apply_rpc(RpcOutcome::Resolved {
        session_id: "other".to_string(),
        interaction_id: "int-1".to_string(),
        result: Err(loom_app_client::ClientError::Transport("boom".to_string())),
    });
    assert!(resolved_effects.is_empty());
    assert!(state.transcript.cells().is_empty());
}

#[test]
fn esc_and_ctrl_c_cancel_when_compacting_even_if_not_running() {
    let mut state = state_ready();
    state.running = false;
    state.activity = Activity::Compacting;
    assert!(state.session_busy());

    let esc = state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    assert_eq!(esc, vec![Effect::Cancel]);

    let ctrl_c = state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )));
    assert_eq!(ctrl_c, vec![Effect::Cancel]);
}

#[test]
fn cancelled_message_end_and_agent_end_finalize_streaming_tool_cells() {
    let mut state = state_ready();
    state.handle_session_event(&event(
        11,
        SessionEvent::MessageStart {
            message_id: "m1".to_string(),
            role: Role::Assistant,
            turn_id: "t1".to_string(),
        },
    ));
    state.handle_session_event(&event(
        12,
        SessionEvent::MessageDelta {
            message_id: "m1".to_string(),
            delta: MessageDelta::ToolCallStart {
                index: 0,
                id: "tc-stream".to_string(),
                name: "shell".to_string(),
            },
        },
    ));
    assert!(state.transcript.cells().iter().any(|cell| {
        matches!(cell.kind(), CellKind::Tool { status, .. } if *status == ToolStatus::Running)
    }));

    let mut cancelled = Message::assistant(vec![]);
    cancelled.stop_reason = Some(StopReason::Cancelled);
    state.handle_session_event(&event(
        13,
        SessionEvent::MessageEnd {
            message_id: "m1".to_string(),
            message: cancelled,
            context: None,
        },
    ));
    state.handle_session_event(&event(
        14,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Cancelled,
        },
    ));

    let still_running = state.transcript.cells().iter().any(|cell| {
        matches!(cell.kind(), CellKind::Tool { status, .. } if *status == ToolStatus::Running)
    });
    assert!(
        !still_running,
        "streamed tool cell must not stay Running after cancel"
    );
    assert!(
        state
            .transcript
            .cells()
            .iter()
            .all(|cell| cell.is_finalized()),
        "all cells must be finalized after AgentEnd"
    );
}

#[test]
fn parent_resync_and_reload_preserve_child_approvals_and_extension_ui() {
    let mut state = state_ready();
    let child_approval = pending_approval_fixture("child-int-1", "child-1", SESSION);
    state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: child_approval,
        },
    ));
    assert_eq!(state.child_pending_approval_count(), 1);
    assert!(state.modals.has_interaction("child-int-1"));

    // Show an extension UI dialog owned by the same session.
    let ui_show = ExtensionUiShowParams {
        session_id: SESSION.to_string(),
        request_id: "ui-1".to_string(),
        extension: "demo".to_string(),
        generation: 1,
        document: UiDocument {
            title: Some("Confirm".to_string()),
            body: vec![UiNode::Text {
                text: "Proceed?".to_string(),
                link: None,
            }],
            actions: Vec::new(),
        },
    };
    state.handle_client_event(ClientEvent::ExtensionUiShow(ui_show.clone()));

    // Parent-only resync snapshot omits child-int-1; child approval stays alive.
    let mut resync_snap = snapshot();
    resync_snap.seq = 12;
    resync_snap.pending_extension_ui = vec![ui_show.clone()];
    let effects = state.apply_rpc(RpcOutcome::Resynced {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult {
            snapshot: resync_snap,
        }),
    });
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::ExtensionUiResolve { .. })),
        "same-session resync must not cancel active extension UI"
    );
    assert_eq!(state.child_pending_approval_count(), 1);
    assert!(state.modals.has_interaction("child-int-1"));

    // Same-session reload also preserves child approval and extension UI.
    let mut reload_snap = snapshot();
    reload_snap.seq = 14;
    reload_snap.pending_extension_ui = vec![ui_show];
    let effects = state.apply_rpc(RpcOutcome::Reloaded {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult {
            snapshot: reload_snap,
        }),
    });
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::ExtensionUiResolve { .. })),
        "same-session reload must not cancel active extension UI"
    );
    assert_eq!(state.child_pending_approval_count(), 1);
    assert!(state.modals.has_interaction("child-int-1"));
}
