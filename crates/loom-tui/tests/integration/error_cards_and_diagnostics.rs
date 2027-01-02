//! Behavior tests for structured error cards, tool error semantic tags, live
//! retry countdowns, in-place compaction timeline cells, `/diagnostics`,
//! toast TTL expiry, and split persistent/transient hint slots.

use std::time::Duration;

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    CompactionOutcome, CompactionTrigger, ContentBlock, DiagnosticEntry, DiagnosticLevel,
    DiagnosticSeverity, ErrorKind, LoomError, ResourceDiagnosticInfo, RetryOutcome, SessionEvent,
    SessionEventParams, SessionInfo, SessionStatus, Snapshot, ToolResult, UiDescriptor,
    UiDescriptorLevel, UiSlot,
};
use loom_protocol::{
    ErrorDisposition, ErrorPhase, ErrorVisibility, FailureOrigin, FailureRecord, SideEffectState,
};
use loom_tui::app::{Activity, AppState, Modal};
use loom_tui::input::{KeyStroke, TermInput};
use loom_tui::theme::Theme;
use loom_tui::transcript::{CellKind, RenderOptions, Transcript};
use loom_tui::view::{compose, render_frame};
use loom_tui::welcome::WelcomeSpec;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use serde_json::json;

fn base_snapshot() -> Snapshot {
    Snapshot {
        session_id: "sess-diag".to_string(),
        log_epoch: 1,
        seq: 1,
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

fn event_params(seq: u64, event: SessionEvent) -> SessionEventParams {
    SessionEventParams {
        session_id: "sess-diag".to_string(),
        log_epoch: 1,
        seq,
        event_id: format!("evt-{seq}"),
        timestamp: 0,
        execution: None,
        frame: None,
        event,
    }
}

fn render_text(state: &mut AppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let theme = Theme::dark();
    terminal
        .draw(|frame| render_frame(frame, state, &theme))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn structured_error_card_renders_badge_status_request_id_and_remediation() {
    let mut state = AppState::from_snapshot(&base_snapshot());
    let mut err = LoomError::new(ErrorKind::Auth, "invalid api key");
    err.provider_code = Some("invalid_x_api_key".to_string());
    err.request_id = Some("req_123".to_string());
    err.details = Some(json!({ "http_status": 401 }));
    state.handle_session_event(&event_params(
        2,
        SessionEvent::Error {
            error: err,
            turn_id: None,
        },
    ));
    let rendered = render_text(&mut state, 100, 12);
    assert!(rendered.contains("┃ [auth]"), "{rendered}");
    assert!(rendered.contains("HTTP 401"), "{rendered}");
    assert!(rendered.contains("req_123"), "{rendered}");
    assert!(rendered.contains("invalid api key"), "{rendered}");
    assert!(
        rendered.contains("check credentials or run /setup"),
        "{rendered}"
    );
}

#[test]
fn snapshot_last_error_renders_as_structured_error_card() {
    let mut snap = base_snapshot();
    snap.info.last_error = Some(FailureRecord {
        origin: FailureOrigin::Provider,
        kind: ErrorKind::ContextOverflow,
        phase: Some(ErrorPhase::Transport),
        retryable: false,
        disposition: ErrorDisposition::CompactAndRetry,
        side_effect: SideEffectState::NotStarted,
        visibility: ErrorVisibility::Both,
        code: None,
        provider_code: None,
        http_status: Some(400),
        retry_after_ms: None,
        request_id: Some("req_ovf".to_string()),
        attempts: 1,
        message: "context limit exceeded".to_string(),
        hint: None,
        source: None,
    });
    let mut state = AppState::from_snapshot(&snap);
    let rendered = render_text(&mut state, 100, 12);
    assert!(rendered.contains("[context_overflow]"), "{rendered}");
    assert!(rendered.contains("context limit exceeded"), "{rendered}");
    assert!(
        rendered.contains("run /compact or switch /model"),
        "{rendered}"
    );
}

#[test]
fn failed_tool_renders_semantic_error_tags() {
    let theme = Theme::dark();
    let cases = [
        (ErrorKind::ToolTimeout, "[timeout]"),
        (ErrorKind::Permission, "[permission denied]"),
        (ErrorKind::InvalidRequest, "[invalid args]"),
        (ErrorKind::Internal, "[panic]"),
    ];
    for (kind, expected_tag) in cases {
        let mut transcript = Transcript::new();
        transcript.apply_event(&SessionEvent::ToolStart {
            tool_call_id: "c1".to_string(),
            tool_name: "run_op".to_string(),
            arguments: json!({}),
        });
        transcript.apply_event(&SessionEvent::ToolEnd {
            tool_call_id: "c1".to_string(),
            tool_name: "run_op".to_string(),
            result: ToolResult {
                content: vec![ContentBlock::text("failed")],
                is_error: true,
                synthetic: false,
                error: Some(LoomError::new(kind, "boom")),
                failure: None,
                structured_output: None,
            },
            is_error: true,
            error: Some(LoomError::new(kind, "boom")),
            duration_ms: Some(12),
            truncated: None,
        });
        let rows = transcript.render_rows(80, 10, &theme, RenderOptions::default());
        let text: String = rows
            .iter()
            .map(|r| {
                r.line
                    .spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains(expected_tag),
            "expected {expected_tag} in {text}"
        );
    }
}

#[test]
fn compaction_timeline_updates_single_cell_in_place() {
    let mut transcript = Transcript::new();
    transcript.apply_event(&SessionEvent::CompactionStart {
        trigger: CompactionTrigger::Manual,
    });
    assert_eq!(transcript.cells().len(), 1);
    match transcript.cells()[0].kind() {
        CellKind::Notice { text, .. } => assert_eq!(text, "── compacting… ──"),
        other => panic!("expected Notice cell, got {other:?}"),
    }
    transcript.apply_event(&SessionEvent::CompactionEnd {
        trigger: CompactionTrigger::Manual,
        outcome: CompactionOutcome::Compacted,
        error: None,
        context: None,
        tokens_before: None,
        summary: None,
    });
    assert_eq!(transcript.cells().len(), 1);
    match transcript.cells()[0].kind() {
        CellKind::Notice { text, .. } => assert_eq!(text, "── compacted ──"),
        other => panic!("expected Notice cell, got {other:?}"),
    }
}

#[test]
fn retry_countdown_decreases_and_successful_retry_avoids_notice_spam() {
    let mut state = AppState::from_snapshot(&base_snapshot());
    state.running = true;
    state.handle_session_event(&event_params(
        2,
        SessionEvent::RetryStart {
            attempt: 2,
            delay_ms: 12_000,
            reason: LoomError::new(ErrorKind::RateLimit, "too many requests"),
            status_code: Some(429),
            provider_code: None,
        },
    ));
    let before = render_text(&mut state, 100, 6);
    assert!(before.contains("retrying 2 in 12s · HTTP 429"), "{before}");
    if let Activity::Retrying { started_at, .. } = &mut state.activity {
        *started_at -= Duration::from_secs(5);
    }
    let after = render_text(&mut state, 100, 6);
    assert!(after.contains("retrying 2 in 7s · HTTP 429"), "{after}");

    state.handle_session_event(&event_params(
        3,
        SessionEvent::RetryEnd {
            attempt: 2,
            outcome: RetryOutcome::Succeeded,
        },
    ));
    assert!(state.transcript.cells().is_empty());
    assert_eq!(state.warning_or_error_diagnostic_count(), 1);
}

#[test]
fn persistent_alert_survives_keypress_and_clears_on_idle_escape_or_new_turn() {
    let mut state = AppState::from_snapshot(&base_snapshot());
    state.handle_session_event(&event_params(
        2,
        SessionEvent::Error {
            error: LoomError::new(ErrorKind::Network, "upstream reset"),
            turn_id: None,
        },
    ));
    state.status_hint = Some("copied selection".to_string());
    state.handle_term(TermInput::Key(KeyStroke::char('x')));
    assert!(state.status_hint.is_none());
    assert_eq!(state.persistent_alert.as_deref(), Some("upstream reset"));

    state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    assert!(state.persistent_alert.is_none());

    state.handle_session_event(&event_params(
        3,
        SessionEvent::Error {
            error: LoomError::new(ErrorKind::Network, "second reset"),
            turn_id: None,
        },
    ));
    assert_eq!(state.persistent_alert.as_deref(), Some("second reset"));
    state.handle_session_event(&event_params(4, SessionEvent::AgentStart));
    assert!(state.persistent_alert.is_none());
}

#[test]
fn diagnostics_modal_groups_deduplicates_and_aliases_warnings_command() {
    let mut state = AppState::from_snapshot(&base_snapshot());
    state.set_welcome(Some(WelcomeSpec::new("sample-app")));
    let mcp_diag = DiagnosticEntry {
        key: "mcp:docs".to_string(),
        source: "mcp".to_string(),
        level: DiagnosticLevel::Error,
        summary: "docs: exited".to_string(),
        detail: Some("stderr trace line".to_string()),
        remediation: Some("run /mcp to inspect or reconnect".to_string()),
    };
    // Transient events carry the current durable seq (1).
    state.handle_session_event(&event_params(
        1,
        SessionEvent::Diagnostic {
            diagnostic: mcp_diag.clone(),
        },
    ));
    state.handle_session_event(&event_params(
        1,
        SessionEvent::Diagnostic {
            diagnostic: mcp_diag,
        },
    ));
    state.diagnostics.insert(
        "resource:collision".to_string(),
        loom_tui::app::ClientDiagnostic {
            key: "resource:collision".to_string(),
            source: "Resource".to_string(),
            level: DiagnosticLevel::Warning,
            summary: "skill overridden".to_string(),
            detail: None,
            remediation: None,
            count: 1,
            from_protocol: false,
        },
    );
    assert_eq!(state.warning_or_error_diagnostic_count(), 2);
    let _ = ResourceDiagnosticInfo {
        code: "c".to_string(),
        severity: DiagnosticSeverity::Warning,
        kind: None,
        name: None,
        path: String::new(),
        replaced_path: None,
        message: "m".to_string(),
    };

    let welcome = render_text(&mut state, 100, 20);
    assert!(
        welcome.contains("⚠ 2 warnings — run /diagnostics to inspect"),
        "{welcome}"
    );
    assert!(welcome.contains("⚠ 2"), "{welcome}");

    state.composer.set_text("/warnings");
    let effects = state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(effects.is_empty());
    assert!(matches!(state.modals.top(), Some(Modal::Diagnostics(_))));
    let modal_text = render_text(&mut state, 100, 20);
    assert!(modal_text.contains("── MCP ──"), "{modal_text}");
    assert!(modal_text.contains("── Resource ──"), "{modal_text}");
    assert!(modal_text.contains("(×2)"), "{modal_text}");
    assert!(modal_text.contains("stderr trace line"), "{modal_text}");
}

#[test]
fn toast_descriptor_auto_expires_after_ttl() {
    let mut state = AppState::from_snapshot(&base_snapshot());
    state.handle_session_event(&event_params(
        2,
        SessionEvent::UiDescriptors {
            descriptors: vec![UiDescriptor {
                extension: "ext".to_string(),
                id: "toast-1".to_string(),
                slot: UiSlot::Toast,
                text: "saved".to_string(),
                title: None,
                detail: None,
                level: Some(UiDescriptorLevel::Success),
                progress: None,
                custom_type: None,
                ephemeral: true,
                ttl_ms: Some(0),
                lines: Vec::new(),
            }],
            render_descriptors: Vec::new(),
        },
    ));
    let scene_before = compose(&mut state, Rect::new(0, 0, 80, 12), &Theme::dark());
    assert!(scene_before.toast.is_some());

    let _ = state.handle_tick();
    let scene_after = compose(&mut state, Rect::new(0, 0, 80, 12), &Theme::dark());
    assert!(scene_after.toast.is_none());
}

#[test]
fn reconnect_detail_and_attempt_persist_across_keypress_and_clear_on_reconnect() {
    let mut state = AppState::from_snapshot(&base_snapshot());
    state.mark_connection_lost(Some("network drop".to_string()));
    state.mark_connection_lost(Some("still offline".to_string()));
    assert!(state.connection_lost);
    assert_eq!(state.reconnect_attempt, 2);

    state.handle_term(TermInput::Key(KeyStroke::char('a')));
    assert!(state.status_hint.is_none());
    assert!(state.connection_lost);

    let text = render_text(&mut state, 120, 6);
    assert!(
        text.contains("connection lost; reconnecting #2 (still offline)..."),
        "{text}"
    );
    assert!(text.contains("⚠ 1"), "{text}");

    state.mark_reconnected();
    assert!(!state.connection_lost);
    assert_eq!(state.reconnect_attempt, 0);
    assert!(state.reconnect_detail.is_none());
    let after = render_text(&mut state, 120, 6);
    assert!(!after.contains("connection lost; reconnecting"), "{after}");
    assert!(!after.contains("⚠ 1"), "{after}");
    assert!(after.contains("reconnected"), "{after}");
}

#[test]
fn protocol_diagnostics_prune_by_origin_regardless_of_source() {
    let mut snap = base_snapshot();
    snap.diagnostics = vec![
        DiagnosticEntry {
            key: "ext:broken".to_string(),
            source: "extension".to_string(),
            level: DiagnosticLevel::Error,
            summary: "ext failed".to_string(),
            detail: None,
            remediation: None,
        },
        DiagnosticEntry {
            key: "runtime:warn".to_string(),
            source: "runtime".to_string(),
            level: DiagnosticLevel::Warning,
            summary: "runtime warning".to_string(),
            detail: None,
            remediation: None,
        },
    ];
    let mut state = AppState::from_snapshot(&snap);
    assert!(state.diagnostics["ext:broken"].from_protocol);
    assert!(state.diagnostics["runtime:warn"].from_protocol);

    // Add a client-originated diagnostic under the same source group.
    state.handle_session_event(&event_params(
        2,
        SessionEvent::Error {
            error: LoomError::new(ErrorKind::RateLimit, "rate limited"),
            turn_id: None,
        },
    ));
    let client_key = state
        .diagnostics
        .keys()
        .find(|k| k.starts_with("model:"))
        .unwrap()
        .clone();
    assert!(!state.diagnostics[&client_key].from_protocol);

    // Refreshing with only runtime:warn prunes ext:broken regardless of source,
    // while keeping the client-originated diagnostic.
    let mut next_snap = base_snapshot();
    next_snap.seq = 3;
    next_snap.diagnostics = vec![snap.diagnostics[1].clone()];
    state.apply_rpc(loom_tui::app::RpcOutcome::Refreshed {
        session_id: next_snap.session_id.clone(),
        result: Ok(loom_app_client::SessionLoadResult {
            snapshot: next_snap,
        }),
    });
    assert!(!state.diagnostics.contains_key("ext:broken"));
    assert!(state.diagnostics.contains_key("runtime:warn"));
    assert!(state.diagnostics.contains_key(&client_key));
}

#[test]
fn session_switch_and_reload_reset_stale_metrics_and_preserve_reveal_mode() {
    use loom_tui::app::{OpenedSession, RpcOutcome};
    use loom_tui::transcript::StreamingRevealMode;

    let mut state = AppState::from_snapshot(&base_snapshot());
    state
        .transcript
        .set_reveal_mode(StreamingRevealMode::Instant);
    state.output_tokens_per_sec = Some(42.0);
    state.running = true;
    state.handle_session_event(&event_params(
        2,
        SessionEvent::Error {
            error: LoomError::new(ErrorKind::Network, "old session error"),
            turn_id: None,
        },
    ));
    assert!(!state.diagnostics.is_empty());

    // Open a different session: clears old diagnostics & throughput, preserves reveal_mode.
    let mut opened_snap = base_snapshot();
    opened_snap.session_id = "sess-new".to_string();
    opened_snap.seq = 1;
    state.apply_rpc(RpcOutcome::Opened(Ok(OpenedSession {
        session_id: "sess-new".to_string(),
        snapshot: Box::new(opened_snap),
        capabilities: Default::default(),
        read_only: false,
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
    })));
    assert!(state.diagnostics.is_empty());
    assert_eq!(state.output_tokens_per_sec, None);
    assert_eq!(state.transcript.reveal_mode(), StreamingRevealMode::Instant);

    // Same-session resync/reload keeps reveal_mode intact.
    let mut same_snap = base_snapshot();
    same_snap.session_id = "sess-new".to_string();
    same_snap.seq = 5;
    state.apply_rpc(RpcOutcome::Resynced {
        session_id: "sess-new".to_string(),
        result: Ok(loom_app_client::SessionLoadResult {
            snapshot: same_snap.clone(),
        }),
    });
    assert_eq!(state.transcript.reveal_mode(), StreamingRevealMode::Instant);

    state.apply_rpc(RpcOutcome::Reloaded {
        session_id: "sess-new".to_string(),
        result: Ok(loom_app_client::SessionLoadResult {
            snapshot: same_snap,
        }),
    });
    assert_eq!(state.transcript.reveal_mode(), StreamingRevealMode::Instant);
}
