mod app_support;

use std::collections::BTreeMap;

use app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    ClientEvent, ExtensionUiAction, ExtensionUiShowParams, SessionEvent, SessionInfo,
    SessionLoadResult, SessionStatus, Snapshot, UiAction, UiActionStyle, UiCspPolicy, UiDocument,
    UiNode, UiResourceDeclaration,
};
use loom_tui::app::AttachmentChip;
use loom_tui::{
    AppState, Effect, InputPrefixSpec, KeyStroke, Modal, RpcOutcome, TermInput, Theme, render_frame,
};

fn key(code: KeyCode) -> KeyStroke {
    KeyStroke::new(code, KeyModifiers::NONE)
}
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

fn render_text(state: &mut AppState, width: u16, height: u16) -> String {
    let theme = Theme::dark();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render_frame(frame, state, &theme))
        .expect("draw frame");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            let mut line = String::new();
            for x in 0..width {
                line.push_str(buffer[(x, y)].symbol());
            }
            line.trim_end_matches(' ').to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn snapshot_with_pending_ui(
    session_id: &str,
    seq: u64,
    pending: Vec<ExtensionUiShowParams>,
) -> Snapshot {
    Snapshot {
        session_id: session_id.to_string(),
        log_epoch: 1,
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
        pending_ui_prompt_count: pending.len(),
        pending_extension_ui: pending,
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

fn show_params(session_id: &str, request_id: &str, document: UiDocument) -> ExtensionUiShowParams {
    ExtensionUiShowParams {
        session_id: session_id.to_string(),
        request_id: request_id.to_string(),
        extension: "ext-demo".to_string(),
        generation: 1,
        document,
    }
}

#[test]
fn resync_reconciles_added_removed_and_updated_extension_ui_modals() {
    let mut state = AppState::from_snapshot(&snapshot_with_pending_ui(
        SESSION,
        1,
        vec![
            show_params(
                SESSION,
                "req-update",
                UiDocument {
                    title: Some("Original".to_string()),
                    body: vec![UiNode::Confirm {
                        id: "keep".to_string(),
                        label: "Keep?".to_string(),
                        default: Some(false),
                    }],
                    actions: Vec::new(),
                },
            ),
            show_params(
                SESSION,
                "req-gone",
                UiDocument {
                    title: Some("Will Close".to_string()),
                    body: vec![UiNode::Text {
                        text: "stale".to_string(),
                        link: None,
                    }],
                    actions: Vec::new(),
                },
            ),
        ],
    ));
    assert_eq!(state.modals.len(), 2);

    let updated_doc = UiDocument {
        title: Some("Refreshed".to_string()),
        body: vec![UiNode::Confirm {
            id: "keep".to_string(),
            label: "Keep updated?".to_string(),
            default: Some(false),
        }],
        actions: Vec::new(),
    };
    let added_doc = UiDocument {
        title: Some("Added".to_string()),
        body: vec![UiNode::Text {
            text: "new".to_string(),
            link: None,
        }],
        actions: Vec::new(),
    };
    let resync_snap = snapshot_with_pending_ui(
        SESSION,
        2,
        vec![
            show_params(SESSION, "req-update", updated_doc.clone()),
            show_params(SESSION, "req-new", added_doc),
        ],
    );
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
        "resync reconciliation must not fabricate resolves"
    );
    assert!(
        state.modals.iter().all(
            |m| !matches!(m, Modal::ExtensionUi { request_id, .. } if request_id == "req-gone")
        )
    );
    let updated_modal = state
        .modals
        .iter()
        .find_map(|m| match m {
            Modal::ExtensionUi {
                request_id,
                document,
                ..
            } if request_id == "req-update" => Some(document),
            _ => None,
        })
        .expect("req-update remains open");
    assert_eq!(updated_modal, &updated_doc);
    assert!(
        state
            .modals
            .iter()
            .any(|m| matches!(m, Modal::ExtensionUi { request_id, .. } if request_id == "req-new"))
    );
}

#[test]
fn input_prefix_with_pending_attachments_does_not_submit_prompt_to_model() {
    let mut state = AppState::from_snapshot(&snapshot_with_pending_ui(SESSION, 1, Vec::new()));
    state.input_prefixes = vec![InputPrefixSpec::new("!", "shell", "Shell")];
    state.attachments.push(AttachmentChip {
        attachment: attachment_ref(),
        name: "note.txt".to_string(),
    });
    state.composer.set_text("!ls -la");
    let effects = state.handle_term(TermInput::Key(key(KeyCode::Enter)));
    assert!(
        !effects.iter().any(|e| matches!(e, Effect::Prompt { .. })),
        "prefix command with pending attachments must not degrade into an LLM prompt: {effects:?}"
    );
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::RunCommand { .. })),
        "prefix command with pending attachments must be blocked: {effects:?}"
    );
    assert_eq!(state.attachments.len(), 1);
    assert_eq!(state.composer.expanded_text(), "!ls -la");
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|hint| hint.contains("attachments")),
        "expected status hint warning, got {:?}",
        state.status_hint
    );
}

#[test]
fn multi_select_code_diff_actions_render_and_submit_array_and_action_id() {
    let doc = UiDocument {
        title: Some("Deploy Review".to_string()),
        body: vec![
            UiNode::MultiSelect {
                id: "services".to_string(),
                label: "Services".to_string(),
                options: vec!["api".into(), "web".into(), "worker".into()],
                default: vec!["api".into()],
            },
            UiNode::Code {
                language: Some("rust".to_string()),
                code: "fn deploy() {}".to_string(),
            },
            UiNode::Diff {
                path: Some("deploy.toml".to_string()),
                diff: "--- a/deploy.toml\n+++ b/deploy.toml\n-v1\n+v2".to_string(),
            },
        ],
        actions: vec![
            UiAction {
                id: "preview".to_string(),
                label: "Preview".to_string(),
                style: UiActionStyle::Default,
            },
            UiAction {
                id: "ship".to_string(),
                label: "Ship".to_string(),
                style: UiActionStyle::Primary,
            },
        ],
    };
    let mut state = AppState::from_snapshot(&snapshot_with_pending_ui(SESSION, 1, Vec::new()));
    state.handle_client_event(ClientEvent::ExtensionUiShow(show_params(
        SESSION, "req-rich", doc,
    )));

    let text = render_text(&mut state, 80, 30);
    assert!(text.contains("Services"), "rendered={text}");
    assert!(text.contains("[x] api"), "rendered={text}");
    assert!(text.contains("[ ] web"), "rendered={text}");
    assert!(text.contains("rust"), "rendered={text}");
    assert!(text.contains("fn deploy() {}"), "rendered={text}");
    assert!(text.contains("deploy.toml"), "rendered={text}");
    assert!(text.contains("+v2"), "rendered={text}");
    assert!(text.contains("[ Preview ]"), "rendered={text}");
    assert!(text.contains("[ Ship ]"), "rendered={text}");

    state.handle_term(TermInput::Key(key(KeyCode::Down)));
    state.handle_term(TermInput::Key(key(KeyCode::Char(' '))));
    state.handle_term(TermInput::Key(key(KeyCode::Tab)));
    state.handle_term(TermInput::Key(key(KeyCode::Right)));
    let effects = state.handle_term(TermInput::Key(key(KeyCode::Enter)));
    let expected_values = BTreeMap::from([("services".to_string(), json!(["api", "web"]))]);
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::ExtensionUiResolve {
                request_id,
                action: ExtensionUiAction::Submitted,
                action_id,
                values,
                ..
            } if request_id == "req-rich"
                && action_id.as_deref() == Some("ship")
                && *values == expected_values
        )),
        "expected submit with action_id=ship and array values, got {effects:?}"
    );
}

#[test]
fn ui_resource_fallback_text_is_displayed_in_widget_slot() {
    let mut state = AppState::from_snapshot(&snapshot_with_pending_ui(SESSION, 1, Vec::new()));
    let resource = UiResourceDeclaration {
        uri: "ui://ext-demo/status".to_string(),
        extension: "ext-demo".to_string(),
        title: Some("Status Panel".to_string()),
        fallback_text: "3 jobs healthy".to_string(),
        structured_content: None,
        csp: UiCspPolicy::default(),
        permissions: Vec::new(),
    };
    state.handle_client_event(ClientEvent::Session(loom_app_client::SessionEventParams {
        session_id: SESSION.to_string(),
        log_epoch: 1,
        seq: 2,
        event_id: "ev-2".to_string(),
        timestamp: 1,
        execution: None,
        frame: None,
        event: SessionEvent::UiResources {
            ui_resources: vec![resource],
        },
    }));
    let frame = render_text(&mut state, 80, 24);
    assert!(
        frame.contains("Status Panel: 3 jobs healthy"),
        "expected resource fallback_text in rendered frame:\n{frame}"
    );
}
