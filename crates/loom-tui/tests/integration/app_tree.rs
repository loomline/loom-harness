use crate::app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{
    ClientError, RpcError, SessionForkResult, SessionLoadResult, SessionSwitchLeafResult,
    SessionTreeNode, SessionTreeResult,
};
use loom_tui::{AppState, Effect, Modal, RpcOutcome};

fn tree_node(
    id: &str,
    parent: Option<&str>,
    kind: &str,
    role: Option<&str>,
    label: &str,
    on_path: bool,
) -> SessionTreeNode {
    SessionTreeNode {
        id: id.to_string(),
        parent_id: parent.map(str::to_string),
        kind: kind.to_string(),
        role: role.map(str::to_string),
        label: Some(label.to_string()),
        user_label: None,
        summary: None,
        on_path,
    }
}

fn session_tree() -> SessionTreeResult {
    SessionTreeResult {
        session_id: SESSION.to_string(),
        leaf: Some("a2".to_string()),
        active_path: vec!["u1".to_string(), "u2".to_string(), "a2".to_string()],
        nodes: vec![
            tree_node("u1", None, "message", Some("user"), "first prompt", true),
            tree_node(
                "a1",
                Some("u1"),
                "message",
                Some("assistant"),
                "first answer",
                false,
            ),
            tree_node(
                "s1",
                Some("a1"),
                "branch_summary",
                None,
                "abandoned branch",
                false,
            ),
            tree_node(
                "u2",
                Some("u1"),
                "message",
                Some("user"),
                "second prompt",
                true,
            ),
            tree_node(
                "a2",
                Some("u2"),
                "message",
                Some("assistant"),
                "second answer",
                true,
            ),
        ],
    }
}

fn open_tree_state() -> AppState {
    let mut state = new_state();
    assert_eq!(run_slash(&mut state, "/tree"), vec![Effect::LoadTree]);
    assert!(
        state
            .apply_rpc(RpcOutcome::Tree {
                session_id: SESSION.to_string(),
                result: Ok(session_tree()),
            })
            .is_empty()
    );
    state
}

fn selected(state: &AppState) -> usize {
    match state.modals.top() {
        Some(Modal::TreePicker { selected, .. }) => *selected,
        other => panic!("expected tree picker, got {other:?}"),
    }
}

#[test]
fn tree_command_opens_picker_and_requests_tree() {
    let mut state = new_state();
    let effects = run_slash(&mut state, "/tree");
    assert_eq!(effects, vec![Effect::LoadTree]);
    match state.modals.top() {
        Some(Modal::TreePicker {
            tree,
            selected,
            collapsed,
            error,
            ..
        }) => {
            assert!(tree.is_none());
            assert_eq!(*selected, 0);
            assert!(collapsed.is_empty());
            assert!(error.is_none());
        }
        other => panic!("expected tree picker, got {other:?}"),
    }

    let mut state = new_state();
    assert!(run_slash(&mut state, "/tree extra").is_empty());
    assert!(state.modals.is_empty());
    assert!(render(&mut state).contains("usage: /tree"));

    let mut state = new_state();
    assert!(run_slash(&mut state, "/help").is_empty());
    match state.modals.top() {
        Some(Modal::Info { body, .. }) => {
            assert!(body.contains("/tree"));
            assert!(body.contains("Browse the session tree and switch branches"));
        }
        other => panic!("expected help modal, got {other:?}"),
    }
}

#[test]
fn tree_result_populates_picker_and_starts_on_leaf() {
    let mut state = open_tree_state();
    match state.modals.top() {
        Some(Modal::TreePicker {
            tree: Some(tree),
            selected,
            error,
            ..
        }) => {
            assert_eq!(tree.leaf.as_deref(), Some("a2"));
            assert_eq!(*selected, 4);
            assert!(error.is_none());
        }
        other => panic!("expected loaded tree picker, got {other:?}"),
    }

    // A refreshed tree with a different leaf moves selection to that leaf and
    // clears any previous collapse state.
    if let Some(Modal::TreePicker { collapsed, .. }) = state.modals.top_mut() {
        collapsed.insert("u1".to_string());
    }
    let mut next = session_tree();
    next.leaf = Some("a1".to_string());
    assert!(
        state
            .apply_rpc(RpcOutcome::Tree {
                session_id: SESSION.to_string(),
                result: Ok(next),
            })
            .is_empty()
    );
    match state.modals.top() {
        Some(Modal::TreePicker {
            selected,
            collapsed,
            ..
        }) => {
            assert_eq!(*selected, 1);
            assert!(collapsed.is_empty());
        }
        other => panic!("expected loaded tree picker, got {other:?}"),
    }
}

#[test]
fn tree_navigation_switches_forks_and_declines_current_leaf() {
    let mut state = open_tree_state();
    assert_eq!(selected(&state), 4);

    // Enter and `s` on the current leaf are declined without closing.
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert!(press(&mut state, ch('s')).is_empty());
    assert_eq!(selected(&state), 4);
    assert!(matches!(state.modals.top(), Some(Modal::TreePicker { .. })));

    // Move from the leaf to its parent, then switch without a summary.
    assert!(press(&mut state, key(KeyCode::Up)).is_empty());
    assert_eq!(selected(&state), 3);
    assert_eq!(
        press(&mut state, key(KeyCode::Enter)),
        vec![Effect::SwitchLeaf {
            entry_id: "u2".to_string(),
            summarize: false,
        }]
    );
    assert!(matches!(state.modals.top(), Some(Modal::TreePicker { .. })));

    // `s` switches with a branch summary.
    assert_eq!(
        press(&mut state, ch('s')),
        vec![Effect::SwitchLeaf {
            entry_id: "u2".to_string(),
            summarize: true,
        }]
    );
    assert_eq!(selected(&state), 3);

    // Fork from an arbitrary selected entry, including the current leaf.
    assert!(press(&mut state, key(KeyCode::Home)).is_empty());
    assert_eq!(selected(&state), 0);
    assert!(press(&mut state, key(KeyCode::Down)).is_empty());
    assert_eq!(selected(&state), 1);
    assert_eq!(
        press(&mut state, ch('f')),
        vec![Effect::Fork(Some("a1".to_string()))]
    );
    assert!(press(&mut state, key(KeyCode::End)).is_empty());
    assert_eq!(selected(&state), 4);
    assert_eq!(
        press(&mut state, ch('f')),
        vec![Effect::Fork(Some("a2".to_string()))]
    );
}

#[test]
fn tree_collapse_expand_and_esc_close() {
    let mut state = open_tree_state();
    assert!(press(&mut state, key(KeyCode::Home)).is_empty());
    assert!(press(&mut state, key(KeyCode::Left)).is_empty());
    match state.modals.top() {
        Some(Modal::TreePicker {
            selected,
            collapsed,
            ..
        }) => {
            assert_eq!(*selected, 0);
            assert!(collapsed.contains("u1"));
        }
        other => panic!("expected tree picker, got {other:?}"),
    }
    // Collapsed subtree leaves only the root visible, so End stays on it.
    assert!(press(&mut state, key(KeyCode::End)).is_empty());
    assert_eq!(selected(&state), 0);
    // Right expands again and navigation reaches the last leaf.
    assert!(press(&mut state, key(KeyCode::Right)).is_empty());
    assert!(press(&mut state, key(KeyCode::End)).is_empty());
    assert_eq!(selected(&state), 4);
    // Left on a leaf jumps to its visible parent row.
    assert!(press(&mut state, key(KeyCode::Left)).is_empty());
    assert_eq!(selected(&state), 3);

    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(state.modals.is_empty());
}

#[test]
fn tree_switch_success_closes_picker_and_reloads_transcript() {
    let mut state = open_tree_state();
    assert!(press(&mut state, key(KeyCode::Up)).is_empty());
    assert_eq!(
        press(&mut state, key(KeyCode::Enter)),
        vec![Effect::SwitchLeaf {
            entry_id: "u2".to_string(),
            summarize: false,
        }]
    );
    let effects = state.apply_rpc(RpcOutcome::SwitchLeaf {
        session_id: SESSION.to_string(),
        result: Ok(SessionSwitchLeafResult {
            session_id: SESSION.to_string(),
            leaf: Some("u2".to_string()),
            summary: None,
        }),
    });
    assert_eq!(effects, vec![Effect::ReloadTranscript]);
    assert!(state.modals.is_empty());

    let mut snap = snapshot_with(vec![
        entry("u1", user_message("first prompt")),
        entry("u2", user_message("second prompt")),
    ]);
    snap.info.name = Some("switched".to_string());
    let effects = state.apply_rpc(RpcOutcome::Reloaded {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult { snapshot: snap }),
    });
    assert_eq!(effects, vec![Effect::RefreshCommands, Effect::LoadModels]);
    let text = render(&mut state);
    assert!(text.contains("second prompt"));
    assert!(!text.contains("first answer"));
    assert_eq!(state.session_id, SESSION);
    assert_eq!(state.info.name.as_deref(), Some("switched"));
    assert_eq!(state.info.model.as_deref(), Some("claude-sonnet"));
}

#[test]
fn tree_switch_error_keeps_picker_open_and_reports() {
    let mut state = open_tree_state();
    assert!(press(&mut state, key(KeyCode::Up)).is_empty());
    assert!(matches!(
        press(&mut state, key(KeyCode::Enter)).as_slice(),
        [Effect::SwitchLeaf { .. }]
    ));
    let busy = ClientError::Rpc(RpcError::new(
        -32003,
        "cannot switch leaf while a turn or compaction is running",
    ));
    assert!(
        state
            .apply_rpc(RpcOutcome::SwitchLeaf {
                session_id: SESSION.to_string(),
                result: Err(busy),
            })
            .is_empty()
    );
    assert!(matches!(state.modals.top(), Some(Modal::TreePicker { .. })));
    state.set_viewport(200, 24);
    assert!(render(&mut state).contains(
        "switch leaf: rpc error (-32003): cannot switch leaf while a turn or compaction is running"
    ));

    let unknown = ClientError::Rpc(RpcError::new(-32602, "unknown entry: nope"));
    assert!(
        state
            .apply_rpc(RpcOutcome::SwitchLeaf {
                session_id: SESSION.to_string(),
                result: Err(unknown),
            })
            .is_empty()
    );
    assert!(matches!(state.modals.top(), Some(Modal::TreePicker { .. })));
    assert!(render(&mut state).contains("switch leaf: rpc error (-32602): unknown entry: nope"));

    assert!(
        state
            .apply_rpc(RpcOutcome::SwitchLeaf {
                session_id: SESSION.to_string(),
                result: Err(ClientError::Disconnected),
            })
            .is_empty()
    );
    assert_eq!(
        state.persistent_alert.as_deref(),
        Some("switch leaf: disconnected")
    );
    assert!(matches!(state.modals.top(), Some(Modal::TreePicker { .. })));
}

#[test]
fn tree_fork_error_keeps_picker_and_success_closes_it() {
    let mut state = open_tree_state();
    assert!(press(&mut state, key(KeyCode::Home)).is_empty());
    assert_eq!(
        press(&mut state, ch('f')),
        vec![Effect::Fork(Some("u1".to_string()))]
    );
    assert!(
        state
            .apply_rpc(RpcOutcome::Fork {
                session_id: state.session_id.clone(),
                result: Err(rpc_error()),
            })
            .is_empty()
    );
    assert!(matches!(state.modals.top(), Some(Modal::TreePicker { .. })));
    assert!(render(&mut state).contains("fork: rpc error (-32000): boom"));

    let effects = state.apply_rpc(RpcOutcome::Fork {
        session_id: state.session_id.clone(),
        result: Ok(SessionForkResult {
            session_id: "forked".to_string(),
            leaf: Some("bs1".to_string()),
        }),
    });
    assert_eq!(effects, vec![Effect::ReloadTranscript]);
    assert!(state.modals.is_empty());
}

#[test]
fn tree_load_error_sets_modal_error_and_late_success_clears_it() {
    let mut state = new_state();
    assert_eq!(run_slash(&mut state, "/tree"), vec![Effect::LoadTree]);
    assert!(
        state
            .apply_rpc(RpcOutcome::Tree {
                session_id: SESSION.to_string(),
                result: Err(rpc_error()),
            })
            .is_empty()
    );
    match state.modals.top() {
        Some(Modal::TreePicker { tree, error, .. }) => {
            assert!(tree.is_none());
            assert_eq!(
                error.as_deref(),
                Some("load tree: rpc error (-32000): boom")
            );
        }
        other => panic!("expected tree picker, got {other:?}"),
    }
    assert!(render(&mut state).contains("load tree: rpc error (-32000): boom"));

    assert!(
        state
            .apply_rpc(RpcOutcome::Tree {
                session_id: SESSION.to_string(),
                result: Ok(session_tree()),
            })
            .is_empty()
    );
    match state.modals.top() {
        Some(Modal::TreePicker {
            tree: Some(tree),
            error,
            selected,
            ..
        }) => {
            assert_eq!(tree.leaf.as_deref(), Some("a2"));
            assert!(error.is_none());
            assert_eq!(*selected, 4);
        }
        other => panic!("expected loaded tree picker, got {other:?}"),
    }
}

#[test]
fn stale_tree_and_switch_outcomes_are_ignored() {
    // Tree result for a different session leaves the loading picker untouched.
    let mut state = new_state();
    assert_eq!(run_slash(&mut state, "/tree"), vec![Effect::LoadTree]);
    assert!(
        state
            .apply_rpc(RpcOutcome::Tree {
                session_id: "other-session".to_string(),
                result: Ok(session_tree()),
            })
            .is_empty()
    );
    assert!(matches!(
        state.modals.top(),
        Some(Modal::TreePicker {
            tree: None,
            selected: 0,
            ..
        })
    ));

    // Tree result whose embedded session id mismatches the state is ignored.
    let mut state = new_state();
    assert_eq!(run_slash(&mut state, "/tree"), vec![Effect::LoadTree]);
    let mut foreign_tree = session_tree();
    foreign_tree.session_id = "other-session".to_string();
    assert!(
        state
            .apply_rpc(RpcOutcome::Tree {
                session_id: SESSION.to_string(),
                result: Ok(foreign_tree),
            })
            .is_empty()
    );
    assert!(matches!(
        state.modals.top(),
        Some(Modal::TreePicker { tree: None, .. })
    ));

    // Error after the picker was closed is not reported.
    let mut closed = new_state();
    closed.apply_rpc(RpcOutcome::Tree {
        session_id: SESSION.to_string(),
        result: Err(rpc_error()),
    });
    assert!(!render(&mut closed).contains("load tree"));

    // Switch error for another session or after the picker closed is ignored.
    let mut state = open_tree_state();
    state.apply_rpc(RpcOutcome::SwitchLeaf {
        session_id: "other-session".to_string(),
        result: Err(rpc_error()),
    });
    assert!(!render(&mut state).contains("switch leaf"));
    assert!(matches!(state.modals.top(), Some(Modal::TreePicker { .. })));

    // Switch error with open picker surfaces inside the modal error slot.
    let mut state = open_tree_state();
    state.apply_rpc(RpcOutcome::SwitchLeaf {
        session_id: SESSION.to_string(),
        result: Err(rpc_error()),
    });
    match state.modals.top() {
        Some(Modal::TreePicker { error, .. }) => {
            assert!(
                error.as_deref().is_some_and(|m| m.contains("switch leaf")),
                "expected switch leaf error in open tree picker, got {error:?}"
            );
        }
        other => panic!("expected open tree picker, got {other:?}"),
    }

    // Switch error after the picker closed is reported to the transcript.
    let mut state = open_tree_state();
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    state.apply_rpc(RpcOutcome::SwitchLeaf {
        session_id: SESSION.to_string(),
        result: Err(rpc_error()),
    });
    assert!(render(&mut state).contains("switch leaf"));

    // Switch success for another session is ignored; embedded mismatch too.
    let mut state = open_tree_state();
    assert!(
        state
            .apply_rpc(RpcOutcome::SwitchLeaf {
                session_id: "other-session".to_string(),
                result: Ok(SessionSwitchLeafResult {
                    session_id: "other-session".to_string(),
                    leaf: None,
                    summary: None,
                }),
            })
            .is_empty()
    );
    assert!(matches!(state.modals.top(), Some(Modal::TreePicker { .. })));

    let mut state = open_tree_state();
    assert!(
        state
            .apply_rpc(RpcOutcome::SwitchLeaf {
                session_id: SESSION.to_string(),
                result: Ok(SessionSwitchLeafResult {
                    session_id: "other-session".to_string(),
                    leaf: None,
                    summary: None,
                }),
            })
            .is_empty()
    );
    assert!(matches!(state.modals.top(), Some(Modal::TreePicker { .. })));
}

#[test]
fn tree_command_uses_configured_default_filter() {
    use loom_tui::{TreeFilterMode, UiPreferences};

    let mut state = new_state();
    state.apply_preferences(&UiPreferences {
        tree_default_filter: Some("no-tools".to_string()),
        ..Default::default()
    });
    assert_eq!(run_slash(&mut state, "/tree"), vec![Effect::LoadTree]);
    match state.modals.top() {
        Some(Modal::TreePicker { filter_mode, .. }) => {
            assert_eq!(*filter_mode, TreeFilterMode::NoTools);
        }
        other => panic!("expected tree picker, got {other:?}"),
    }

    let mut state = new_state();
    state.apply_preferences(&UiPreferences {
        tree_default_filter: Some("user-only".to_string()),
        ..Default::default()
    });
    assert_eq!(run_slash(&mut state, "/tree"), vec![Effect::LoadTree]);
    match state.modals.top() {
        Some(Modal::TreePicker { filter_mode, .. }) => {
            assert_eq!(*filter_mode, TreeFilterMode::UserOnly);
        }
        other => panic!("expected tree picker, got {other:?}"),
    }
}
