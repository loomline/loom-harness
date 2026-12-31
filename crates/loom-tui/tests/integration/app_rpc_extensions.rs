use crate::app_support::*;
use loom_app_client::{
    AttachmentCommitResult, ClientError, CommandKind, CommandListResult, CommandRunResult,
    ExtensionInfo, ExtensionListResult, ExtensionReloadResult, ServerCapabilities, SessionEvent,
    SessionLoadResult,
};
use loom_tui::{Activity, Effect, Modal, RpcOutcome};

#[test]
fn commands_changed_event_triggers_refresh_commands_without_advancing_cursor() {
    let mut state = new_state();
    let before_seq = state.cursor().unwrap().seq;
    let effects = state.handle_session_event(&event(before_seq, SessionEvent::CommandsChanged));
    assert_eq!(effects, vec![Effect::RefreshCommands]);
    assert_eq!(state.cursor().unwrap().seq, before_seq);

    // Without advertised `command/list`, CommandsChanged does not emit RefreshCommands.
    let mut unsupported = new_state();
    unsupported.set_capabilities(ServerCapabilities::default());
    let effects =
        unsupported.handle_session_event(&event(before_seq, SessionEvent::CommandsChanged));
    assert!(effects.is_empty());
}

#[test]
fn extensions_reloaded_emits_refresh_commands_and_updates_commands() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::ExtensionsReloaded {
        session_id: SESSION.to_string(),
        result: Ok(ExtensionReloadResult {
            reloaded: false,
            diagnostics: Vec::new(),
        }),
    });
    assert!(effects.is_empty());
    assert!(render(&mut state).contains("extensions unchanged"));

    let effects = state.apply_rpc(RpcOutcome::ExtensionsReloaded {
        session_id: SESSION.to_string(),
        result: Ok(ExtensionReloadResult {
            reloaded: true,
            diagnostics: Vec::new(),
        }),
    });
    assert_eq!(effects, vec![Effect::RefreshCommands, Effect::LoadModels]);
    assert!(render(&mut state).contains("extensions reloaded"));

    // Stale command list for another session is ignored.
    let effects = state.apply_rpc(RpcOutcome::Commands {
        session_id: "other-session".to_string(),
        result: Ok(CommandListResult {
            commands: vec![command("stale", "Stale command", CommandKind::Extension)],
            diagnostics: Vec::new(),
        }),
    });
    assert!(effects.is_empty());
    assert!(!state.commands.iter().any(|cmd| cmd.name == "stale"));

    // Matching session updates merged commands and palette registry.
    let effects = state.apply_rpc(RpcOutcome::Commands {
        session_id: state.session_id.clone(),
        result: Ok(CommandListResult {
            commands: vec![command("fresh", "Fresh command", CommandKind::Extension)],
            diagnostics: Vec::new(),
        }),
    });
    assert!(effects.is_empty());
    assert!(state.commands.iter().any(|cmd| cmd.name == "fresh"));
    assert!(
        state
            .palette
            .commands()
            .iter()
            .any(|cmd| cmd.name == "fresh")
    );
    assert!(!state.commands.iter().any(|cmd| cmd.name == "model"));

    // Without advertised command/list, reload skips command refresh.
    let mut no_cmd_list = new_state();
    no_cmd_list.set_capabilities(ServerCapabilities::default());
    let effects = no_cmd_list.apply_rpc(RpcOutcome::ExtensionsReloaded {
        session_id: SESSION.to_string(),
        result: Ok(ExtensionReloadResult {
            reloaded: true,
            diagnostics: Vec::new(),
        }),
    });
    assert!(effects.is_empty());
}

#[test]
fn extensions_outcomes_open_info_or_notice() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Extensions {
        session_id: SESSION.to_string(),
        result: Ok(ExtensionListResult {
            generation: 3,
            extensions: vec![ExtensionInfo {
                name: "lint".to_string(),
                version: "1.2.0".to_string(),
                source: Some("local".to_string()),
                api_version: Some("1".to_string()),
                capabilities: vec!["commands".to_string()],
                errors: vec!["missing hook".to_string()],
            }],
        }),
    });
    assert!(effects.is_empty());
    match state.modals.top() {
        Some(Modal::Info { title, body, .. }) => {
            assert_eq!(title, "Extensions");
            assert!(body.contains("generation: 3"));
            assert!(body.contains("lint 1.2.0 (api v1) — local"));
            assert!(body.contains("capabilities: commands"));
            assert!(body.contains("error: missing hook"));
        }
        other => panic!("expected extensions info modal, got {other:?}"),
    }

    let mut state = new_state();
    state.apply_rpc(RpcOutcome::ExtensionsReloaded {
        session_id: SESSION.to_string(),
        result: Ok(ExtensionReloadResult {
            reloaded: true,
            diagnostics: Vec::new(),
        }),
    });
    assert!(render(&mut state).contains("extensions reloaded"));

    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Extensions {
        session_id: SESSION.to_string(),
        result: Err(rpc_error()),
    });
    assert!(render(&mut state).contains("list extensions: rpc error (-32000): boom"));
}

#[test]
fn attachment_success_adds_chip_and_error_is_reported() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Attachment {
        session_id: SESSION.to_string(),
        name: "note.txt".to_string(),
        result: Ok(AttachmentCommitResult {
            attachment_ref: attachment_ref(),
        }),
    });
    assert!(effects.is_empty());
    assert_eq!(state.attachments.len(), 1);
    assert_eq!(state.attachments[0].name, "note.txt");
    assert_eq!(state.attachments[0].attachment, attachment_ref());

    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Attachment {
        session_id: SESSION.to_string(),
        name: "note.txt".to_string(),
        result: Err(transport_error()),
    });
    assert!(state.attachments.is_empty());
    assert!(render(&mut state).contains("attach note.txt: transport error: closed"));
}

#[test]
fn generic_error_outcome_reports_and_sets_hint_only_when_disconnected() {
    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Error {
        session_id: None,
        context: "upload",
        error: transport_error(),
    });
    assert!(render(&mut state).contains("upload: transport error: closed"));
    assert!(state.status_hint.is_none());

    let mut state = new_state();
    state.apply_rpc(RpcOutcome::Error {
        session_id: None,
        context: "upload",
        error: ClientError::Disconnected,
    });
    assert_eq!(
        state.persistent_alert.as_deref(),
        Some("upload: disconnected")
    );
}

#[test]
fn client_error_converts_to_generic_outcome() {
    let outcome = RpcOutcome::from(rpc_error());
    assert_eq!(
        outcome,
        RpcOutcome::Error {
            session_id: None,
            context: "client error",
            error: rpc_error(),
        }
    );
    let mut state = new_state();
    state.apply_rpc(outcome);
    assert!(render(&mut state).contains("client error: rpc error (-32000): boom"));
}

#[test]
fn activity_busy_predicate() {
    assert!(!Activity::Idle.is_busy());
    assert!(Activity::Working.is_busy());
    assert!(Activity::Compacting.is_busy());
    assert!(
        Activity::Retrying {
            attempt: 1,
            delay_ms: 10,
            started_at: std::time::Instant::now(),
            status_code: None,
        }
        .is_busy()
    );
}

#[test]
fn extensions_reloaded_resync_reload_and_command_run_refresh_models() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::ExtensionsReloaded {
        session_id: SESSION.to_string(),
        result: Ok(ExtensionReloadResult {
            reloaded: true,
            diagnostics: Vec::new(),
        }),
    });
    assert!(effects.contains(&Effect::RefreshCommands));
    assert!(effects.contains(&Effect::LoadModels));

    let mut snap = snapshot();
    snap.seq = 20;
    let effects = state.apply_rpc(RpcOutcome::Resynced {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult {
            snapshot: snap.clone(),
        }),
    });
    assert!(effects.contains(&Effect::RefreshCommands));
    assert!(effects.contains(&Effect::LoadModels));

    let effects = state.apply_rpc(RpcOutcome::Reloaded {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult { snapshot: snap }),
    });
    assert!(effects.contains(&Effect::RefreshCommands));
    assert!(effects.contains(&Effect::LoadModels));

    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "reload".to_string(),
        result: Ok(CommandRunResult::display("ok")),
    });
    assert!(effects.contains(&Effect::RefreshSnapshot));
    assert!(effects.contains(&Effect::RefreshCommands));
    assert!(effects.contains(&Effect::LoadModels));

    let mut no_models = new_state();
    no_models.set_capabilities(ServerCapabilities::default());
    let effects = no_models.apply_rpc(RpcOutcome::ExtensionsReloaded {
        session_id: SESSION.to_string(),
        result: Ok(ExtensionReloadResult {
            reloaded: true,
            diagnostics: Vec::new(),
        }),
    });
    assert!(!effects.contains(&Effect::LoadModels));
}
