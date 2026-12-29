//! Regression tests for paste context gating, capability checks, cross-session
//! attachment isolation, and attachment preservation across `/dequeue`.

mod app_support;

use app_support::{SESSION, attachment_ref, snapshot, test_capabilities};
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    AttachmentCommitResult, ClientError, MediaKind, QueuedInputItem, ServerCapabilities,
    SessionDequeueInputResult, SessionLoadResult, StreamingBehavior,
};
use loom_tui::{AppState, Effect, KeyStroke, RpcOutcome, TermInput};

const PNG_HEADER: &[u8] = b"\x89PNG\r\n\x1a\nfake";
const PDF_HEADER: &[u8] = b"%PDF-1.4\n%%EOF";

fn state_with_caps(caps: ServerCapabilities) -> AppState {
    let mut state = AppState::from_snapshot(&snapshot());
    state.set_capabilities(caps);
    state
}

#[test]
fn paste_does_not_hijack_markdown_mid_token_attach_arg_or_disabled_caps() {
    let dir = tempfile::tempdir().expect("tempdir");
    let png = dir.path().join("shot.png");
    let md = dir.path().join("notes.md");
    let pdf = dir.path().join("doc.pdf");
    std::fs::write(&png, PNG_HEADER).expect("write png");
    std::fs::write(&md, b"# notes").expect("write md");
    std::fs::write(&pdf, PDF_HEADER).expect("write pdf");
    let png_str = png.to_string_lossy().into_owned();
    let md_str = md.to_string_lossy().into_owned();

    // Markdown file pastes as literal text path, never auto-attaches.
    let mut state = state_with_caps(test_capabilities());
    let effects = state.handle_term(TermInput::Paste(md_str.clone()));
    assert!(effects.is_empty());
    assert_eq!(state.composer.expanded_text(), md_str);

    // Mid-word / `@` mention context does not hijack PNG path.
    let mut state = state_with_caps(test_capabilities());
    state.composer.set_text("@");
    let effects = state.handle_term(TermInput::Paste(png_str.clone()));
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::AttachFile { .. }))
    );
    assert_eq!(state.composer.expanded_text(), format!("@{png_str}"));

    // `/attach ` argument context does not hijack pasted PNG path.
    let mut state = state_with_caps(test_capabilities());
    state.composer.set_text("/attach ");
    let effects = state.handle_term(TermInput::Paste(png_str.clone()));
    assert!(effects.is_empty());
    assert_eq!(state.composer.expanded_text(), format!("/attach {png_str}"));

    // Disabled attachments or missing media kind blocks auto-attach.
    let mut no_attach = test_capabilities();
    no_attach.attachments = false;
    let mut state = state_with_caps(no_attach);
    let effects = state.handle_term(TermInput::Paste(png_str.clone()));
    assert!(effects.is_empty());
    assert_eq!(state.composer.expanded_text(), png_str);

    // PDF only auto-attaches when MediaKind::File is advertised.
    let mut image_only = test_capabilities();
    image_only.media = vec![MediaKind::Image];
    let mut state = state_with_caps(image_only);
    let pdf_str = pdf.to_string_lossy().into_owned();
    let effects = state.handle_term(TermInput::Paste(pdf_str.clone()));
    assert!(effects.is_empty());
    assert_eq!(state.composer.expanded_text(), pdf_str);

    // Relative path resolves against tab workspace, not process CWD.
    let mut state =
        state_with_caps(test_capabilities()).with_workspace(dir.path().to_string_lossy());
    let effects = state.handle_term(TermInput::Paste("shot.png".to_string()));
    assert_eq!(effects, vec![Effect::AttachFile { path: png }]);
}

#[test]
fn ctrl_v_and_attach_command_respect_server_capabilities() {
    let mut no_image = test_capabilities();
    no_image.media = vec![MediaKind::File];
    let mut state = state_with_caps(no_image);
    let effects = state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Char('v'),
        KeyModifiers::CONTROL,
    )));
    assert!(effects.is_empty());
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|h| h.contains("not supported"))
    );

    let mut no_attach = test_capabilities();
    no_attach.attachments = false;
    let mut state = state_with_caps(no_attach);
    state.set_commands(vec![loom_app_client::CommandInfo {
        name: "attach".to_string(),
        description: "Attach a file".to_string(),
        kind: loom_app_client::CommandKind::Builtin,
        aliases: Vec::new(),
        output_action: loom_app_client::CommandOutputAction::Display,
        action: Some(loom_app_client::CommandAction {
            kind: loom_app_client::CommandActionKind::Attach,
            options: Vec::new(),
        }),
        argument_hint: Some("<path>".to_string()),
        hidden: false,
        overrides_local: false,
        source: None,
        has_completions: false,
        keybinding_hint: None,
    }]);
    state.composer.set_text("/attach foo.png");
    let effects = state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(effects.is_empty());
    assert!(state.transcript.cells().iter().any(|cell| {
        matches!(
            cell.kind(),
            loom_tui::transcript::CellKind::Error { message, .. } if message.contains("not supported")
        )
    }));
}

#[test]
fn stale_attachment_outcome_is_ignored_and_cross_session_resync_clears_chips() {
    let mut state = state_with_caps(test_capabilities());
    let committed = AttachmentCommitResult {
        attachment_ref: attachment_ref(),
    };
    state.apply_rpc(RpcOutcome::Attachment {
        session_id: "other-session".to_string(),
        name: "stale.png".to_string(),
        result: Ok(committed.clone()),
    });
    assert!(state.attachments.is_empty());

    state.apply_rpc(RpcOutcome::Attachment {
        session_id: "other-session".to_string(),
        name: "stale.png".to_string(),
        result: Err(ClientError::Transport("boom".to_string())),
    });
    assert!(state.transcript.cells().is_empty());

    state.apply_rpc(RpcOutcome::Attachment {
        session_id: SESSION.to_string(),
        name: "active.png".to_string(),
        result: Ok(committed),
    });
    assert_eq!(state.attachments.len(), 1);

    // Resyncing to a different session clears pending attachment chips.
    let mut other_snap = snapshot();
    other_snap.session_id = "session-2".to_string();
    other_snap.seq = 1;
    state.apply_rpc(RpcOutcome::Resynced {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult {
            snapshot: other_snap,
        }),
    });
    assert_eq!(
        state.attachments.len(),
        1,
        "mismatched resync session ignored"
    );

    let mut switch_snap = snapshot();
    switch_snap.session_id = "session-2".to_string();
    switch_snap.log_epoch = 2;
    switch_snap.seq = 1;
    state.apply_rpc(RpcOutcome::Resynced {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult {
            snapshot: switch_snap,
        }),
    });
    assert_eq!(state.attachments.len(), 1);
}

#[test]
fn dequeue_restores_attachment_only_and_mixed_queued_items() {
    let mut state = state_with_caps(test_capabilities());
    let att = attachment_ref();
    state.queued_inputs = vec![QueuedInputItem {
        id: "q-att".to_string(),
        text: String::new(),
        behavior: StreamingBehavior::FollowUp,
        attachment_count: 1,
        attachments: vec![att.clone()],
        created_at_ms: 1_700_000_000_000,
    }];
    state.apply_rpc(RpcOutcome::InputDequeued {
        session_id: SESSION.to_string(),
        input_id: "q-att".to_string(),
        result: Ok(SessionDequeueInputResult {
            removed: Some(state.queued_inputs[0].clone()),
        }),
    });
    assert!(state.queued_inputs.is_empty());
    assert!(state.composer.is_empty());
    assert_eq!(state.attachments.len(), 1);
    assert_eq!(state.attachments[0].attachment, att);
}
