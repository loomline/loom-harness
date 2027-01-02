use crate::app_support::*;
use loom_app_client::{
    ExtensionStateLevel, ExtensionStateSnapshot, ExtensionStateStatus, SessionEvent,
    SessionLoadResult, Snapshot,
};
use loom_tui::{OpenedSession, RpcOutcome};
use serde_json::{Value, json};

fn status(text: &str, level: ExtensionStateLevel) -> ExtensionStateStatus {
    ExtensionStateStatus {
        text: text.to_string(),
        level,
    }
}

fn ext_state(
    extension: &str,
    key: &str,
    revision: u64,
    value: Value,
    status: Option<ExtensionStateStatus>,
) -> ExtensionStateSnapshot {
    ExtensionStateSnapshot {
        extension: extension.to_string(),
        key: key.to_string(),
        revision,
        value,
        status,
    }
}

fn pairs(state: &loom_tui::AppState) -> Vec<(&str, &str, u64)> {
    state
        .extension_states
        .iter()
        .map(|entry| (entry.extension.as_str(), entry.key.as_str(), entry.revision))
        .collect()
}

#[test]
fn snapshot_hydrates_extension_states_sorted_and_deduped_by_highest_revision() {
    let mut snap = snapshot();
    snap.extension_states = vec![
        ext_state(
            "zeta",
            "a",
            3,
            json!({"value": 3}),
            Some(status("zeta-a-latest", ExtensionStateLevel::Info)),
        ),
        ext_state(
            "alpha",
            "b",
            1,
            json!({"value": 1}),
            Some(status("alpha-b", ExtensionStateLevel::Warning)),
        ),
        ext_state(
            "zeta",
            "a",
            2,
            json!({"value": 2}),
            Some(status("zeta-a-stale", ExtensionStateLevel::Info)),
        ),
    ];

    let state = state_with(&snap);
    assert_eq!(
        pairs(&state),
        vec![("alpha", "b", 1), ("zeta", "a", 3)],
        "states must be sorted by (extension, key) with the highest revision kept"
    );
    assert_eq!(state.extension_states[1].value, json!({"value": 3}));
    assert_eq!(
        state.extension_states[1]
            .status
            .as_ref()
            .map(|status| status.text.as_str()),
        Some("zeta-a-latest")
    );
}

#[test]
fn extension_state_events_update_state_without_adding_transcript_rows() {
    let mut state = new_state();
    let cells_before = state.transcript.cells().len();

    let effects = state.handle_session_event(&event(
        11,
        SessionEvent::ExtensionState {
            extension: "zeta".to_string(),
            key: "goal".to_string(),
            revision: 2,
            value: json!({"status": "active", "step": 2}),
            status: Some(status("active 2/5", ExtensionStateLevel::Success)),
        },
    ));
    assert!(effects.is_empty());
    assert_eq!(state.transcript.cells().len(), cells_before);
    assert_eq!(pairs(&state), vec![("zeta", "goal", 2)]);

    state.handle_session_event(&event(
        12,
        SessionEvent::ExtensionState {
            extension: "alpha".to_string(),
            key: "lint".to_string(),
            revision: 1,
            value: json!({"count": 1}),
            status: Some(status("1 warning", ExtensionStateLevel::Warning)),
        },
    ));
    assert_eq!(
        pairs(&state),
        vec![("alpha", "lint", 1), ("zeta", "goal", 2)]
    );

    // Newer revision replaces value and status.
    state.handle_session_event(&event(
        13,
        SessionEvent::ExtensionState {
            extension: "zeta".to_string(),
            key: "goal".to_string(),
            revision: 3,
            value: json!({"status": "active", "step": 3}),
            status: Some(status("active 3/5", ExtensionStateLevel::Success)),
        },
    ));
    let goal = &state.extension_states[1];
    assert_eq!(goal.revision, 3);
    assert_eq!(goal.value, json!({"status": "active", "step": 3}));
    assert_eq!(
        goal.status.as_ref().map(|status| status.text.as_str()),
        Some("active 3/5")
    );

    // Strictly lower revision is ignored.
    state.handle_session_event(&event(
        14,
        SessionEvent::ExtensionState {
            extension: "zeta".to_string(),
            key: "goal".to_string(),
            revision: 2,
            value: json!({"status": "stale"}),
            status: Some(status("stale", ExtensionStateLevel::Error)),
        },
    ));
    let goal = &state.extension_states[1];
    assert_eq!(goal.revision, 3);
    assert_eq!(goal.value, json!({"status": "active", "step": 3}));
    assert_eq!(
        goal.status.as_ref().map(|status| status.text.as_str()),
        Some("active 3/5")
    );

    // Equal revision is accepted and replaces the snapshot.
    state.handle_session_event(&event(
        15,
        SessionEvent::ExtensionState {
            extension: "zeta".to_string(),
            key: "goal".to_string(),
            revision: 3,
            value: json!({"status": "paused"}),
            status: None,
        },
    ));
    let goal = &state.extension_states[1];
    assert_eq!(goal.revision, 3);
    assert_eq!(goal.value, json!({"status": "paused"}));
    assert!(goal.status.is_none());
}

#[test]
fn reopened_reloaded_and_refreshed_snapshots_replace_extension_states() {
    let mut state = new_state();
    state.handle_session_event(&event(
        11,
        SessionEvent::ExtensionState {
            extension: "loom-goal".to_string(),
            key: "old".to_string(),
            revision: 1,
            value: json!({}),
            status: Some(status("old", ExtensionStateLevel::Info)),
        },
    ));
    assert_eq!(pairs(&state), vec![("loom-goal", "old", 1)]);

    let mut reloaded: Snapshot = snapshot();
    reloaded.seq = 20;
    reloaded.extension_states = vec![ext_state(
        "loom-goal",
        "goal",
        5,
        json!({"status": "active"}),
        Some(status("reloaded", ExtensionStateLevel::Success)),
    )];
    state.apply_rpc(RpcOutcome::Reloaded {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult { snapshot: reloaded }),
    });
    assert_eq!(pairs(&state), vec![("loom-goal", "goal", 5)]);

    let mut opened = snapshot();
    opened.session_id = "session-2".to_string();
    opened.extension_states = vec![
        ext_state(
            "beta",
            "k",
            2,
            json!({}),
            Some(status("beta", ExtensionStateLevel::Info)),
        ),
        ext_state(
            "alpha",
            "k",
            1,
            json!({}),
            Some(status("alpha", ExtensionStateLevel::Info)),
        ),
    ];
    state.apply_rpc(RpcOutcome::Opened(Ok(OpenedSession {
        session_id: "session-2".to_string(),
        snapshot: Box::new(opened),
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
        capabilities: test_capabilities(),
        read_only: false,
    })));
    assert_eq!(pairs(&state), vec![("alpha", "k", 1), ("beta", "k", 2)]);

    let mut refreshed = snapshot();
    refreshed.session_id = "session-2".to_string();
    refreshed.seq = 30;
    refreshed.extension_states = vec![ext_state(
        "loom-goal",
        "goal",
        7,
        json!({}),
        Some(status("refreshed", ExtensionStateLevel::Info)),
    )];
    state.apply_rpc(RpcOutcome::Refreshed {
        session_id: "session-2".to_string(),
        result: Ok(SessionLoadResult {
            snapshot: refreshed,
        }),
    });
    assert_eq!(pairs(&state), vec![("loom-goal", "goal", 7)]);
}
