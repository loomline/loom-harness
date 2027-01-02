//! Tests for authoritative queued-input state transitions and PendingInputPreview.

use crate::app_support::{event, snapshot, test_capabilities};
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    QueuedInputItem, SessionDequeueInputResult, SessionEvent, StreamingBehavior, methods,
};
use loom_tui::app::{AppState, Effect, OpenedSession, RpcOutcome};
use loom_tui::input::{KeyStroke, TermInput};
use loom_tui::theme::Theme;
use loom_tui::view::compose;
use ratatui::layout::Rect;

fn item(id: &str, text: &str, behavior: StreamingBehavior) -> QueuedInputItem {
    QueuedInputItem {
        id: id.to_string(),
        text: text.to_string(),
        behavior,
        attachment_count: 0,
        attachments: Vec::new(),
        created_at_ms: 1_700_000_000_000,
    }
}

fn scene_text(scene: &loom_tui::view::Scene) -> String {
    let mut out = String::new();
    if let Some(region) = &scene.queued_inputs {
        for line in &region.lines {
            for span in &line.spans {
                out.push_str(&span.content);
            }
            out.push('\n');
        }
    }
    out
}

#[test]
fn snapshot_paths_and_live_event_seed_queued_inputs() {
    let mut snap = snapshot();
    snap.queued_inputs = vec![item("q-1", "initial", StreamingBehavior::FollowUp)];
    let mut state = AppState::from_snapshot(&snap);
    state.set_capabilities(test_capabilities());
    assert_eq!(state.queued_inputs.len(), 1);
    assert_eq!(state.queued_inputs[0].id, "q-1");

    // apply_opened
    let mut opened_snap = snapshot();
    opened_snap.queued_inputs = vec![item("q-2", "opened", StreamingBehavior::Steer)];
    let _ = state.apply_rpc(RpcOutcome::Opened(Ok(OpenedSession {
        session_id: opened_snap.session_id.clone(),
        snapshot: Box::new(opened_snap),
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
        capabilities: test_capabilities(),
        read_only: false,
    })));
    assert_eq!(state.queued_inputs[0].id, "q-2");

    // apply_resync
    let mut resync_snap = snapshot();
    resync_snap.seq = 20;
    resync_snap.queued_inputs = vec![item("q-3", "resynced", StreamingBehavior::FollowUp)];
    let _ = state.apply_rpc(RpcOutcome::Resynced {
        session_id: resync_snap.session_id.clone(),
        result: Ok(loom_app_client::SessionLoadResult {
            snapshot: resync_snap,
        }),
    });
    assert_eq!(state.queued_inputs[0].id, "q-3");

    // apply_reloaded
    let mut reload_snap = snapshot();
    reload_snap.seq = 30;
    reload_snap.queued_inputs = vec![item("q-4", "reloaded", StreamingBehavior::Steer)];
    let _ = state.apply_rpc(RpcOutcome::Reloaded {
        session_id: reload_snap.session_id.clone(),
        result: Ok(loom_app_client::SessionLoadResult {
            snapshot: reload_snap,
        }),
    });
    assert_eq!(state.queued_inputs[0].id, "q-4");

    // Live transient event replaces queue without advancing durable seq.
    let updated = vec![item("q-5", "live", StreamingBehavior::FollowUp)];
    let _ = state.handle_session_event(&event(
        30,
        SessionEvent::QueuedInputsUpdated {
            items: updated.clone(),
        },
    ));
    assert_eq!(state.queued_inputs, updated);
    assert_eq!(state.cursor().unwrap().seq, 30);
}

#[test]
fn alt_up_and_dequeue_command_restore_last_item_and_preserve_draft() {
    let mut snap = snapshot();
    snap.queued_inputs = vec![
        item("q-1", "first queued", StreamingBehavior::Steer),
        item("q-2", "second queued", StreamingBehavior::FollowUp),
    ];
    let mut state = AppState::from_snapshot(&snap);
    let mut caps = test_capabilities();
    caps.methods
        .push(methods::SESSION_DEQUEUE_INPUT.to_string());
    state.set_capabilities(caps);

    let effects = state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Up,
        KeyModifiers::ALT,
    )));
    assert_eq!(
        effects,
        vec![Effect::DequeueInput {
            session_id: snap.session_id.clone(),
            input_id: "q-2".to_string(),
        }]
    );

    // Empty composer is replaced with the restored text.
    let _ = state.apply_rpc(RpcOutcome::InputDequeued {
        session_id: snap.session_id.clone(),
        input_id: "q-2".to_string(),
        result: Ok(SessionDequeueInputResult {
            removed: Some(item("q-2", "second queued", StreamingBehavior::FollowUp)),
        }),
    });
    assert_eq!(state.composer.expanded_text(), "second queued");
    assert_eq!(state.status_hint.as_deref(), Some("restored queued input"));
    assert_eq!(state.queued_inputs.len(), 1);

    // Slash command `/dequeue` targets the remaining item and preserves an existing draft.
    state.composer.set_text("/dequeue");
    let slash_effects = state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(
        slash_effects,
        vec![Effect::DequeueInput {
            session_id: snap.session_id.clone(),
            input_id: "q-1".to_string(),
        }]
    );
    state.composer.set_text("current draft");
    let _ = state.apply_rpc(RpcOutcome::InputDequeued {
        session_id: snap.session_id.clone(),
        input_id: "q-1".to_string(),
        result: Ok(SessionDequeueInputResult {
            removed: Some(item("q-1", "first queued", StreamingBehavior::Steer)),
        }),
    });
    assert_eq!(
        state.composer.expanded_text(),
        "first queued\ncurrent draft"
    );
    assert_eq!(state.status_hint.as_deref(), Some("restored queued input"));
    assert!(state.queued_inputs.is_empty());
}

#[test]
fn dequeue_none_reports_already_delivered_and_prunes_item() {
    let mut snap = snapshot();
    snap.queued_inputs = vec![item("q-9", "too late", StreamingBehavior::Steer)];
    let mut state = AppState::from_snapshot(&snap);
    let _ = state.apply_rpc(RpcOutcome::InputDequeued {
        session_id: snap.session_id,
        input_id: "q-9".to_string(),
        result: Ok(SessionDequeueInputResult { removed: None }),
    });
    assert!(state.queued_inputs.is_empty());
    assert_eq!(
        state.status_hint.as_deref(),
        Some("queued input already delivered")
    );
}

#[test]
fn preview_renders_normal_overflow_and_short_heights_above_composer() {
    let mut snap = snapshot();
    snap.queued_inputs = vec![
        item("q-1", "steer one\nline two", StreamingBehavior::Steer),
        item("q-2", "follow two", StreamingBehavior::FollowUp),
        item("q-3", "follow three", StreamingBehavior::FollowUp),
        item("q-4", "follow four", StreamingBehavior::FollowUp),
    ];
    let mut state = AppState::from_snapshot(&snap);
    let theme = Theme::dark();

    let normal = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    let preview = normal
        .queued_inputs
        .as_ref()
        .expect("queued preview visible");
    let composer = normal.composer.as_ref().expect("composer visible");
    assert_eq!(preview.area.y + preview.area.height, composer.area.y);
    let rendered = scene_text(&normal);
    assert!(rendered.contains("Alt+Up / /dequeue to edit last"));
    assert!(rendered.contains("↳ [steer] steer one line two"));
    assert!(rendered.contains("↳ [follow-up] follow two"));
    assert!(rendered.contains("↳ [follow-up] follow three"));
    assert!(rendered.contains("+1 more"));
    assert!(!rendered.contains("follow four"));

    let short = compose(&mut state, Rect::new(0, 0, 80, 12), &theme);
    let short_preview = short
        .queued_inputs
        .as_ref()
        .expect("compact preview visible");
    assert_eq!(short_preview.area.height, 1);
    let short_text = scene_text(&short);
    assert!(short_text.contains("Queued: 4 (Alt+Up edit last)"));

    state.queued_inputs.clear();
    let empty = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    assert!(empty.queued_inputs.is_none());
}
