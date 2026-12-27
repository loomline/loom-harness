//! Regression tests for prompt failure recovery and steering capability gating.

#[path = "app_support/mod.rs"]
mod app_support;

use app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{
    CommandKind, CommandOutputAction, CommandRunResult, PromptContent, SessionPromptResult,
    StreamingBehavior, SubsessionDescriptor, SubsessionPhase, SubsessionState, TriggerKind,
};
use loom_tui::editor::MentionAtom;
use loom_tui::{AttachmentChip, Effect, RpcOutcome};

fn subsession(child_id: &str, label: &str) -> SubsessionDescriptor {
    SubsessionDescriptor {
        child_session_id: child_id.to_string(),
        parent_session_id: SESSION.to_string(),
        label: label.to_string(),
        description: format!("Task for {label}"),
        state: SubsessionState::Running,
        pause_reason: None,
        phase: SubsessionPhase::Running,
        started_at_ms: Some(1_000),
        ended_at_ms: None,
        duration_ms: Some(1_000),
        model: None,
        color: None,
        tool_use_id: None,
        pending_approvals: 0,
        interactive: true,
    }
}

fn chip(name: &str) -> AttachmentChip {
    let mut reference = attachment_ref();
    reference.name = name.to_string();
    AttachmentChip {
        attachment: reference,
        name: name.to_string(),
    }
}

#[test]
fn prompt_failure_restores_draft_text_and_attachments_when_composer_empty() {
    let mut state = new_state();
    state.attachments.push(chip("notes.txt"));
    type_text(&mut state, "check this file");

    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(effects.as_slice(), [Effect::Prompt { .. }]));
    assert!(state.composer.is_empty());
    assert!(state.attachments.is_empty());

    state.apply_rpc(RpcOutcome::Prompt(Err(rpc_error())));

    assert_eq!(state.composer.expanded_text(), "check this file");
    assert_eq!(state.attachments.len(), 1);
    assert_eq!(state.attachments[0].name, "notes.txt");
}

#[test]
fn prompt_failure_preserves_new_composer_draft_and_restores_attachments() {
    let mut state = new_state();
    state.attachments.push(chip("first.png"));
    type_text(&mut state, "first draft");
    let _ = press(&mut state, key(KeyCode::Enter));

    // User begins composing a second draft before the first prompt fails.
    type_text(&mut state, "second draft");
    state.attachments.push(chip("second.png"));

    state.apply_rpc(RpcOutcome::Prompt(Err(rpc_error())));

    assert_eq!(state.composer.expanded_text(), "second draft");
    let names: Vec<&str> = state
        .attachments
        .iter()
        .map(|item| item.name.as_str())
        .collect();
    assert_eq!(names, vec!["first.png", "second.png"]);
    assert!(state.status_hint.is_some());
}

#[test]
fn prompt_failure_from_previous_session_does_not_overwrite_new_session() {
    let mut state = new_state();
    state.attachments.push(chip("old.txt"));
    type_text(&mut state, "old session draft");
    let _ = press(&mut state, key(KeyCode::Enter));

    let mut next_snapshot = snapshot();
    next_snapshot.session_id = "session-2".to_string();
    state.apply_rpc(RpcOutcome::Opened(Ok(loom_tui::OpenedSession {
        session_id: "session-2".to_string(),
        snapshot: Box::new(next_snapshot),
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
        capabilities: test_capabilities(),
    })));
    type_text(&mut state, "new session draft");

    state.apply_rpc(RpcOutcome::Prompt(Err(rpc_error())));

    assert_eq!(state.composer.expanded_text(), "new session draft");
    assert!(state.attachments.is_empty());
}

#[test]
fn command_run_submit_does_not_pop_user_prompt_draft() {
    let mut state = new_state();
    // First queue a command-run SubmitToModel prompt.
    let cmd_effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "brief".to_string(),
        result: Ok(CommandRunResult {
            output: "Generated prompt".to_string(),
            command: Some(command("brief", "Brief", CommandKind::Template)),
            output_action: CommandOutputAction::SubmitToModel,
        }),
    });
    assert!(matches!(cmd_effects.as_slice(), [Effect::Prompt { .. }]));

    // Then user submits their own prompt with text and an attachment.
    state.attachments.push(chip("user.txt"));
    type_text(&mut state, "user prompt");
    let user_effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(user_effects.as_slice(), [Effect::Prompt { .. }]));

    // The command-run prompt succeeds first; the user prompt fails second.
    state.apply_rpc(RpcOutcome::Prompt(Ok(SessionPromptResult {
        turn_id: Some("t1".to_string()),
        queued: false,
    })));
    state.apply_rpc(RpcOutcome::Prompt(Err(rpc_error())));

    assert_eq!(state.composer.expanded_text(), "user prompt");
    assert_eq!(state.attachments.len(), 1);
    assert_eq!(state.attachments[0].name, "user.txt");
}

#[test]
fn dm_prompt_failure_restores_mention_atom_and_attachments() {
    let mut state = new_state();
    state.subsessions = vec![subsession("child-w1", "worker")];
    state.composer.replace_range_with_mention(
        0,
        0,
        MentionAtom {
            kind: TriggerKind::Subsession,
            id: "child-w1".to_string(),
            label: "worker".to_string(),
            insert_text: "@worker:".to_string(),
        },
    );
    type_text(&mut state, "check logs");
    state.attachments.push(chip("trace.log"));

    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(effects.as_slice(), [Effect::PromptTarget { .. }]));
    assert!(state.composer.is_empty());
    assert!(state.attachments.is_empty());

    state.apply_rpc(RpcOutcome::Prompt(Err(rpc_error())));

    assert_eq!(state.composer.expanded_text(), "@worker: check logs");
    assert!(matches!(
        state.composer.atoms().first(),
        Some(loom_tui::editor::Atom::Mention {
            kind: TriggerKind::Subsession,
            id,
            ..
        }) if id == "child-w1"
    ));
    assert_eq!(state.attachments.len(), 1);
    assert_eq!(state.attachments[0].name, "trace.log");
}

#[test]
fn submit_while_running_falls_back_to_follow_up_without_steering_capability() {
    let mut state = new_state();
    let mut caps = test_capabilities();
    caps.steering.clear();
    state.set_capabilities(caps);
    state.running = true;

    let effects = submit_text(&mut state, "wait for turn");
    assert_eq!(
        effects,
        vec![Effect::Prompt {
            content: vec![PromptContent::Text {
                text: "wait for turn".to_string(),
            }],
            behavior: StreamingBehavior::FollowUp,
        }]
    );
}

#[test]
fn dm_submit_falls_back_to_follow_up_without_steering_capability() {
    let mut state = new_state();
    let mut caps = test_capabilities();
    caps.steering.clear();
    state.set_capabilities(caps);
    state.subsessions = vec![subsession("child-w1", "worker")];
    state.composer.replace_range_with_mention(
        0,
        0,
        MentionAtom {
            kind: TriggerKind::Subsession,
            id: "child-w1".to_string(),
            label: "worker".to_string(),
            insert_text: "@worker:".to_string(),
        },
    );
    type_text(&mut state, "status");

    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::PromptTarget {
            session_id: "child-w1".to_string(),
            content: vec![PromptContent::Text {
                text: "status".to_string(),
            }],
            behavior: StreamingBehavior::FollowUp,
        }]
    );
}

#[test]
fn command_run_submit_while_running_falls_back_to_follow_up_without_steering_capability() {
    let mut state = new_state();
    let mut caps = test_capabilities();
    caps.steering.clear();
    state.set_capabilities(caps);
    state.running = true;

    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "brief".to_string(),
        result: Ok(CommandRunResult {
            output: "Summarize".to_string(),
            command: Some(command("brief", "Brief", CommandKind::Template)),
            output_action: CommandOutputAction::SubmitToModel,
        }),
    });
    assert_eq!(
        effects,
        vec![Effect::Prompt {
            content: vec![PromptContent::Text {
                text: "Summarize".to_string(),
            }],
            behavior: StreamingBehavior::FollowUp,
        }]
    );
}

#[test]
fn prompt_ok_queued_sets_status_hint() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Prompt(Ok(SessionPromptResult {
        turn_id: None,
        queued: true,
    })));
    assert!(effects.is_empty());
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|hint| hint.contains("queued")),
        "expected queued status hint, got {:?}",
        state.status_hint
    );
    let scene = loom_tui::compose(
        &mut state,
        ratatui::layout::Rect::new(0, 0, 100, 20),
        &loom_tui::Theme::dark(),
    );
    let footer = scene
        .footer
        .expect("footer")
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect::<String>();
    assert!(footer.contains("queued"), "footer missing queued: {footer}");
}
