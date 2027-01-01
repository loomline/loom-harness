use crate::app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{
    CommandAction, CommandActionKind, CommandKind, ServerCapabilities, SubsessionDescriptor,
    SubsessionPhase, SubsessionState, methods,
};
use loom_tui::{Effect, Modal};

fn agents_command() -> loom_app_client::CommandInfo {
    let mut cmd = command("agents", "Inspect subsessions", CommandKind::Extension);
    cmd.action = Some(CommandAction::new(CommandActionKind::InspectSubsessions));
    cmd
}

#[test]
fn subsession_modal_gates_fork_key_for_child_sessions_and_missing_capability() {
    // 1. Child session disables `f` even when server advertises `session/fork`.
    let mut child_state = new_state();
    child_state.set_commands(vec![agents_command()]);
    child_state.subsession = Some(SubsessionDescriptor {
        child_session_id: SESSION.to_string(),
        parent_session_id: "parent-1".to_string(),
        root_session_id: None,
        label: "worker".to_string(),
        description: String::new(),
        state: SubsessionState::Idle,
        pause_reason: None,
        phase: SubsessionPhase::Finished,
        model: None,
        duration_ms: None,
        started_at_ms: None,
        ended_at_ms: None,
        last_activity_at_ms: None,
        current_activity: None,
        error: None,
        usage: None,
        color: None,
        tool_use_id: None,
        depth: Some(1),
        pending_approvals: 0,
        interactive: true,
    });
    run_slash(&mut child_state, "/agents");
    let effects = press(&mut child_state, key(KeyCode::Char('f')));
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::ForkWithProfile { .. } | Effect::Fork(_))),
        "child session must not emit fork effect: {effects:?}"
    );
    match child_state.modals.top() {
        Some(Modal::Subsessions(modal)) => {
            assert!(!modal.fork_supported);
            assert!(
                modal
                    .error
                    .as_deref()
                    .is_some_and(|msg| msg.contains("fork")),
                "expected clear fork-disabled hint, got {:?}",
                modal.error
            );
        }
        other => panic!("expected subsessions modal, got {other:?}"),
    }

    // 2. Root session without `session/fork` capability also gates `f`.
    let mut no_fork = new_state();
    let caps = ServerCapabilities {
        methods: vec![methods::SESSION_LIST.to_string()],
        ..ServerCapabilities::default()
    };
    no_fork.set_capabilities(caps);
    no_fork.set_commands(vec![agents_command()]);
    run_slash(&mut no_fork, "/agents");
    let effects = press(&mut no_fork, key(KeyCode::Char('f')));
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::ForkWithProfile { .. } | Effect::Fork(_))),
        "missing session/fork capability must not emit fork effect: {effects:?}"
    );
    match no_fork.modals.top() {
        Some(Modal::Subsessions(modal)) => {
            assert!(!modal.fork_supported);
            assert!(modal.error.is_some());
        }
        other => panic!("expected subsessions modal, got {other:?}"),
    }

    // 3. Root session with `session/fork` keeps `f` enabled.
    let mut root = new_state();
    root.set_commands(vec![agents_command()]);
    run_slash(&mut root, "/agents");
    let effects = press(&mut root, key(KeyCode::Char('f')));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::ForkWithProfile { .. })),
        "root session with session/fork must emit ForkWithProfile: {effects:?}"
    );
}
