use loom_app_client::{CompactionOutcome, ContextUsage, SessionEvent, SessionEventParams};

use super::footer::footer_line;
use super::format::{format_cache_hit, format_session_cache_hit};
use crate::theme::Theme;

fn make_state() -> crate::app::AppState {
    let snapshot = loom_app_client::Snapshot {
        session_id: "session-1".to_string(),
        log_epoch: 1,
        seq: 1,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: loom_app_client::SessionStatus::Idle,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info: loom_app_client::SessionInfo::default(),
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
    };
    crate::app::AppState::from_snapshot(&snapshot).with_workspace("/work")
}

fn event(seq: u64, event: SessionEvent) -> SessionEventParams {
    SessionEventParams {
        session_id: "session-1".to_string(),
        log_epoch: 1,
        seq,
        event_id: format!("ev-{seq}"),
        timestamp: 0,
        execution: None,
        frame: None,
        event,
    }
}

fn line_text(line: &ratatui::text::Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

#[test]
fn cache_hit_formats_only_when_reported_and_non_empty() {
    assert_eq!(
        format_cache_hit(&ContextUsage {
            prompt_tokens: 1_000,
            context_window: 200_000,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            ..Default::default()
        }),
        None
    );
    assert_eq!(
        format_cache_hit(&ContextUsage {
            prompt_tokens: 0,
            context_window: 200_000,
            cache_read_input_tokens: Some(0),
            cache_creation_input_tokens: None,
            ..Default::default()
        }),
        None
    );
    assert_eq!(
        format_cache_hit(&ContextUsage {
            prompt_tokens: 1_000,
            context_window: 200_000,
            cache_read_input_tokens: Some(820),
            cache_creation_input_tokens: Some(100),
            ..Default::default()
        })
        .as_deref(),
        Some("cache 82.0%")
    );
    assert_eq!(
        format_cache_hit(&ContextUsage {
            prompt_tokens: 1_000,
            context_window: 200_000,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: Some(500),
            ..Default::default()
        })
        .as_deref(),
        Some("cache 0.0%")
    );
}

#[test]
fn cache_rates_render_one_decimal_and_unrounded_boundaries() {
    let third = ContextUsage {
        prompt_tokens: 3,
        context_window: 200_000,
        cache_read_input_tokens: Some(1),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    };
    assert_eq!(format_cache_hit(&third).as_deref(), Some("cache 33.3%"));

    let near_full = ContextUsage {
        prompt_tokens: 1_000,
        context_window: 200_000,
        cache_read_input_tokens: Some(999),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    };
    assert_eq!(format_cache_hit(&near_full).as_deref(), Some("cache 99.9%"));

    let rounds_to_full = ContextUsage {
        prompt_tokens: 10_000,
        context_window: 200_000,
        cache_read_input_tokens: Some(9_996),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    };
    assert_eq!(
        format_cache_hit(&rounds_to_full).as_deref(),
        Some("cache 100.0%")
    );

    let missing_read = ContextUsage {
        session_prompt_tokens: Some(1_000),
        session_cache_read_tokens: None,
        ..Default::default()
    };
    assert_eq!(format_session_cache_hit(&missing_read), None);

    let session_third = ContextUsage {
        session_prompt_tokens: Some(3),
        session_cache_read_tokens: Some(1),
        ..Default::default()
    };
    assert_eq!(
        format_session_cache_hit(&session_third).as_deref(),
        Some("33.3%")
    );
}

#[test]
fn footer_keeps_calm_style_on_dilution_and_warns_on_true_cache_miss() {
    let theme = Theme::dark();
    let mut state = make_state();
    state.show_session_id = false;
    state.context = Some(ContextUsage {
        prompt_tokens: 35_000,
        context_window: 200_000,
        cache_read_input_tokens: Some(20_000),
        cache_creation_input_tokens: Some(0),
        prev_prompt_tokens: Some(20_000),
        missed_cache_tokens: Some(0),
        session_cache_read_tokens: Some(20_000),
        session_prompt_tokens: Some(35_000),
        session_missed_cache_tokens: Some(0),
    });
    let diluted_line = footer_line(&state, 120, &theme);
    let diluted_cache_span = diluted_line
        .spans
        .iter()
        .find(|s| s.content.contains("cache 57.1%"))
        .expect("diluted cache span");
    assert_eq!(diluted_cache_span.style, theme.footer);

    state.context = Some(ContextUsage {
        prompt_tokens: 113_088,
        context_window: 200_000,
        cache_read_input_tokens: Some(72_448),
        cache_creation_input_tokens: Some(0),
        prev_prompt_tokens: Some(114_539),
        missed_cache_tokens: Some(40_640),
        session_cache_read_tokens: Some(2_712_629),
        session_prompt_tokens: Some(3_064_728),
        session_missed_cache_tokens: Some(147_623),
    });
    let miss_line = footer_line(&state, 120, &theme);
    let miss_cache_span = miss_line
        .spans
        .iter()
        .find(|s| s.content.contains("cache 64.1%"))
        .expect("miss cache span");
    assert_eq!(miss_cache_span.style, theme.warning);
}

#[test]
fn cache_miss_diagnostic_event_records_warning_and_usage_report_shows_totals() {
    let mut state = make_state();
    state.context = Some(ContextUsage {
        prompt_tokens: 113_088,
        context_window: 200_000,
        cache_read_input_tokens: Some(72_448),
        cache_creation_input_tokens: Some(0),
        prev_prompt_tokens: Some(114_539),
        missed_cache_tokens: Some(40_640),
        session_cache_read_tokens: Some(2_712_629),
        session_prompt_tokens: Some(3_064_728),
        session_missed_cache_tokens: Some(147_623),
    });
    let _ = state.handle_session_event(&event(
        2,
        SessionEvent::CacheMissDiagnostic {
            context_epoch: 3,
            missed_tokens: 40_640,
            prev_prompt_tokens: 114_539,
            curr_prompt_tokens: 113_088,
            cache_read_tokens: 72_448,
            epoch_switch_reason: Some("microcompact".into()),
            idle_gap_secs: Some(1_076),
            model_changed: false,
        },
    ));
    assert!(state.diagnostics.values().any(|d| d.source == "Runtime"
        && d.summary.contains("40.6k")
        && d.summary.contains("microcompact")));
    let body = state.usage_report_text();
    assert!(body.contains("session cache hit: 88.5%"), "body: {body}");
    assert!(
        body.contains("session missed cache tokens: 147623"),
        "body: {body}"
    );
    assert!(
        body.contains("last call missed cache tokens: 40640"),
        "body: {body}"
    );
}

#[test]
fn footer_shows_unknown_context_after_compaction_and_clears_it_on_usage() {
    let theme = Theme::dark();
    let mut state = make_state();
    state.show_session_id = false;
    state.context = Some(ContextUsage {
        prompt_tokens: 190_000,
        context_window: 200_000,
        cache_read_input_tokens: None,
        ..Default::default()
    });
    let _ = state.handle_session_event(&event(
        2,
        SessionEvent::CompactionEnd {
            trigger: loom_app_client::CompactionTrigger::Manual,
            outcome: CompactionOutcome::Compacted,
            error: None,
            context: None,
            tokens_before: Some(190_000),
            summary: None,
        },
    ));
    assert!(line_text(&footer_line(&state, 120, &theme)).contains("ctx ?/200k"));

    let mut info = state.info.clone();
    info.context = None;
    let _ = state.handle_session_event(&event(3, SessionEvent::StateChanged { info }));
    assert!(line_text(&footer_line(&state, 120, &theme)).contains("ctx ?/200k"));

    let _ = state.handle_session_event(&event(
        4,
        SessionEvent::MessageEnd {
            message_id: "m1".to_string(),
            message: loom_app_client::Message::user("ok"),
            context: Some(ContextUsage {
                prompt_tokens: 12_500,
                context_window: 200_000,
                cache_read_input_tokens: Some(12_000),
                ..Default::default()
            }),
        },
    ));
    let text = line_text(&footer_line(&state, 120, &theme));
    assert!(text.contains("ctx 12.5k/200k 6%"), "{text}");
    assert!(!text.contains("ctx ?/"), "{text}");
}

#[test]
fn footer_falls_back_to_session_info_for_model_thinking_and_permission() {
    let theme = Theme::dark();
    let mut state = make_state();
    state.show_session_id = false;
    state.info.model = Some("deepseek-v4".to_string());
    state.info.thinking_level = Some("high".to_string());
    state.info.permission_mode = Some("default".to_string());
    state.ui_descriptors.clear();

    let text = line_text(&footer_line(&state, 160, &theme));
    assert!(text.contains("deepseek-v4"), "{text}");
    assert!(text.contains("thinking: high"), "{text}");
    assert!(text.contains("perm: default"), "{text}");
}

#[test]
fn permission_descriptor_suppression_matches_exact_id_only() {
    use loom_app_client::{UiDescriptor, UiSlot};

    let theme = Theme::dark();
    let mut state = make_state();
    state.show_session_id = false;
    state.info.permission_mode = Some("accept-edits".to_string());
    state.ui_descriptors.clear();
    state.ui_descriptors.insert(
        ("ext".to_string(), "permission-audit".to_string()),
        UiDescriptor {
            extension: "ext".to_string(),
            id: "permission-audit".to_string(),
            slot: UiSlot::Footer,
            text: "audit: ok".to_string(),
            title: None,
            detail: None,
            level: None,
            progress: None,
            custom_type: None,
            ephemeral: false,
            ttl_ms: None,
            lines: Vec::new(),
        },
    );

    let text = line_text(&footer_line(&state, 160, &theme));
    assert!(
        text.contains("perm: "),
        "permission fallback must show: {text}"
    );
    assert!(text.contains("audit: ok"), "{text}");
}
