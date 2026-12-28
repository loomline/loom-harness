//! Regression tests for slot-level render descriptor merging, bounded
//! `structured_content` fallback, display-only Markdown transforms, and
//! advisory `KeybindingHint` precedence.

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    CommandInfo, CommandKind, CommandOutputAction, ContentBlock, ContextTrust, KeybindingHint,
    Message, MessageProvenance, Role, SessionEvent, SessionEventParams, SessionInfo, SessionStatus,
    Snapshot, SnapshotMessage, ToolResult, UiRenderDescriptor, UiRenderKind, UiRenderSlots,
};
use loom_tui::{
    Action, AppState, CellKind, Context, Effect, KeyMap, KeyStroke, MAX_MARKDOWN_TRANSFORM_BYTES,
    MarkdownTransform, RunOptions, SessionTarget, TermInput, Theme,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

fn empty_snapshot() -> Snapshot {
    Snapshot {
        session_id: "sess-1".to_string(),
        log_epoch: 1,
        seq: 1,
        commit_seq: loom_app_client::CommitSeq::new(0),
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

fn event(seq: u64, payload: SessionEvent) -> SessionEventParams {
    SessionEventParams {
        session_id: "sess-1".to_string(),
        log_epoch: 1,
        seq,
        event_id: format!("e-{seq}"),
        timestamp: 0,
        execution: None,
        frame: None,
        event: payload,
    }
}

fn draw_text(state: &mut AppState, width: u16, height: u16) -> String {
    let theme = Theme::dark();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| loom_tui::render_frame(frame, state, &theme))
        .expect("draw frame");
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn cmd(name: &str, hint: Option<KeybindingHint>) -> CommandInfo {
    CommandInfo {
        name: name.to_string(),
        description: format!("{name} command"),
        kind: CommandKind::Extension,
        source: Some("ext".to_string()),
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: hint,
    }
}

#[test]
fn tool_render_slots_merge_over_default_chrome_and_preserve_status_output_duration() {
    let mut snap = empty_snapshot();
    snap.ui_render_descriptors = vec![UiRenderDescriptor {
        extension: "ext".to_string(),
        kind: UiRenderKind::Tool,
        custom_type: "lookup".to_string(),
        fallback_text: "ignored when slots override".to_string(),
        title: None,
        label: None,
        accent: Some("#33aa88".to_string()),
        structured_content: None,
        slots: Some(UiRenderSlots {
            header: Some("Custom Lookup Header".to_string()),
            summary: Some("Cached result summary".to_string()),
            body: None,
            detail: Some("Expanded detail payload".to_string()),
        }),
        group_key: None,
        group_label: None,
    }];
    let mut state = AppState::from_snapshot(&snap);
    state.handle_session_event(&event(
        2,
        SessionEvent::ToolStart {
            tool_call_id: "c1".to_string(),
            tool_name: "lookup".to_string(),
            arguments: json!({"q": "rust"}),
        },
    ));
    state.handle_session_event(&event(
        3,
        SessionEvent::ToolEnd {
            tool_call_id: "c1".to_string(),
            tool_name: "lookup".to_string(),
            result: ToolResult::text("default tool output"),
            is_error: false,
            error: None,
            duration_ms: Some(125),
            truncated: None,
        },
    ));

    let collapsed = draw_text(&mut state, 100, 14);
    assert!(collapsed.contains('✓'), "status marker lost: {collapsed}");
    assert!(
        collapsed.contains("Custom Lookup Header"),
        "slot header missing: {collapsed}"
    );
    assert!(
        collapsed.contains("Cached result summary"),
        "slot summary missing: {collapsed}"
    );
    assert!(
        collapsed.contains("default tool output"),
        "omitted body slot must preserve default tool output: {collapsed}"
    );
    assert!(
        collapsed.contains("125 ms"),
        "omitted duration chrome lost: {collapsed}"
    );
    assert!(
        !collapsed.contains("Expanded detail payload"),
        "detail slot should wait for expanded view: {collapsed}"
    );

    state.options.tools_expanded = true;
    let expanded = draw_text(&mut state, 100, 16);
    assert!(
        expanded.contains("Expanded detail payload"),
        "expanded view must show detail slot: {expanded}"
    );
}

#[test]
fn structured_content_renders_bounded_sanitized_fallback_when_fallback_text_is_empty() {
    let mut snap = empty_snapshot();
    let long_value = "a".repeat(2048);
    snap.ui_render_descriptors = vec![UiRenderDescriptor {
        extension: "ext".to_string(),
        kind: UiRenderKind::Message,
        custom_type: "metric".to_string(),
        fallback_text: String::new(),
        title: Some("Metric".to_string()),
        label: None,
        accent: None,
        structured_content: Some(json!({
            "label": "latency\u{001b}[31m",
            "z_blob": long_value,
        })),
        slots: None,
        group_key: None,
        group_label: None,
    }];
    snap.messages = vec![SnapshotMessage {
        entry_id: Some("m1".to_string()),
        message: Message::new(Role::User, vec![ContentBlock::custom("metric", json!({}))])
            .with_provenance(MessageProvenance {
                source: "extension:ext".to_string(),
                trust: ContextTrust::Trusted,
                kind: "custom".to_string(),
            }),
    }];
    let mut state = AppState::from_snapshot(&snap);
    let rendered = draw_text(&mut state, 100, 24);
    assert!(
        rendered.contains("Metric"),
        "descriptor title missing: {rendered}"
    );
    assert!(
        rendered.contains("latency"),
        "structured_content text missing: {rendered}"
    );
    assert!(
        !rendered.contains("\u{001b}[31m"),
        "ANSI escape leaked from structured_content"
    );
    assert!(
        rendered.contains('…'),
        "oversized structured_content must be truncated with ellipsis: {rendered}"
    );
}

#[test]
fn message_render_slots_merge_with_descriptor_title_and_fallback() {
    let mut snap = empty_snapshot();
    snap.ui_render_descriptors = vec![UiRenderDescriptor {
        extension: "ext".to_string(),
        kind: UiRenderKind::Message,
        custom_type: "card".to_string(),
        fallback_text: "default fallback body".to_string(),
        title: Some("DefaultTitle".to_string()),
        label: Some("v-label".to_string()),
        accent: None,
        structured_content: None,
        slots: Some(UiRenderSlots {
            header: None,
            summary: Some("short summary".to_string()),
            body: None,
            detail: Some("extra detail".to_string()),
        }),
        group_key: None,
        group_label: None,
    }];
    snap.messages = vec![SnapshotMessage {
        entry_id: Some("m1".to_string()),
        message: Message::new(Role::User, vec![ContentBlock::custom("card", json!({}))])
            .with_provenance(MessageProvenance {
                source: "extension:ext".to_string(),
                trust: ContextTrust::Trusted,
                kind: "custom".to_string(),
            }),
    }];
    let mut state = AppState::from_snapshot(&snap);
    let text = draw_text(&mut state, 80, 14);
    assert!(text.contains("DefaultTitle"), "{text}");
    assert!(text.contains("v-label"), "{text}");
    assert!(text.contains("short summary"), "{text}");
    assert!(text.contains("default fallback body"), "{text}");
    assert!(text.contains("extra detail"), "{text}");
}

struct PrefixTransform(&'static str);

impl MarkdownTransform for PrefixTransform {
    fn transform(&self, markdown: &str) -> String {
        format!("{}{markdown}", self.0)
    }
}

struct OverflowTransform;

impl MarkdownTransform for OverflowTransform {
    fn transform(&self, _markdown: &str) -> String {
        "x".repeat(MAX_MARKDOWN_TRANSFORM_BYTES + 1)
    }
}

struct EmptyTransform;

impl MarkdownTransform for EmptyTransform {
    fn transform(&self, _markdown: &str) -> String {
        String::new()
    }
}

#[test]
fn markdown_transforms_run_in_order_stay_display_only_and_fall_back_on_empty_or_overflow() {
    let mut snap = empty_snapshot();
    snap.messages = vec![SnapshotMessage {
        entry_id: Some("a1".to_string()),
        message: Message::new(
            Role::Assistant,
            vec![ContentBlock::text("original body text")],
        ),
    }];

    let options = RunOptions::new(SessionTarget::New { model: None })
        .with_markdown_transform(Arc::new(PrefixTransform("[A] ")))
        .with_markdown_transform(Arc::new(PrefixTransform("[B] ")));
    let mut state = AppState::from_snapshot(&snap);
    state.set_markdown_transforms(options.markdown_transforms);

    let rendered = draw_text(&mut state, 80, 10);
    assert!(
        rendered.contains("[B] [A] original body text"),
        "transforms must run in registration order: {rendered}"
    );
    let original_preserved = state.transcript.cells().iter().any(|cell| {
        matches!(
            cell.kind(),
            CellKind::Assistant { parts, .. }
                if parts.iter().any(|p| matches!(p, loom_tui::AssistantPart::Text(t) if t == "original body text"))
        )
    });
    assert!(
        original_preserved,
        "display-only transform must never mutate stored transcript text"
    );

    let overflow = RunOptions::new(SessionTarget::New { model: None })
        .with_markdown_transform(Arc::new(PrefixTransform("[PRE] ")))
        .with_markdown_transform(Arc::new(OverflowTransform));
    state.set_markdown_transforms(overflow.markdown_transforms);
    let rendered_overflow = draw_text(&mut state, 80, 10);
    assert!(
        rendered_overflow.contains("original body text"),
        "overflow must fall back to original input: {rendered_overflow}"
    );
    assert!(
        !rendered_overflow.contains("[PRE]"),
        "overflow must revert to original untransformed input: {rendered_overflow}"
    );

    let empty = RunOptions::new(SessionTarget::New { model: None })
        .with_markdown_transform(Arc::new(PrefixTransform("[PRE] ")))
        .with_markdown_transform(Arc::new(EmptyTransform));
    state.set_markdown_transforms(empty.markdown_transforms);
    let rendered_empty = draw_text(&mut state, 80, 10);
    assert!(
        rendered_empty.contains("original body text"),
        "empty transform output must fall back to original input: {rendered_empty}"
    );
    assert!(
        !rendered_empty.contains("[PRE]"),
        "empty output must revert to original untransformed input: {rendered_empty}"
    );
}

#[test]
fn keybinding_hints_never_override_user_or_reserved_keys_and_free_chord_runs_command() {
    let mut state = AppState::from_snapshot(&empty_snapshot());
    let mut user_keymap = KeyMap::default_keymap();
    let user_key = KeyStroke::new(KeyCode::Char('y'), KeyModifiers::ALT);
    user_keymap
        .bind(Context::Global, user_key, Action::Help)
        .expect("bind user key");
    let unbind_key = KeyStroke::new(KeyCode::Char('u'), KeyModifiers::ALT);
    user_keymap.unbind(Context::Global, unbind_key);
    state.set_keymap(user_keymap);

    let free_key = KeyStroke::new(KeyCode::Char('j'), KeyModifiers::ALT);
    state.set_commands(vec![
        cmd(
            "hijack_ctrl_c",
            Some(KeybindingHint {
                chord: "ctrl+c".to_string(),
                description: Some("attempt hijack".to_string()),
            }),
        ),
        cmd(
            "hijack_ctrl_d",
            Some(KeybindingHint {
                chord: "ctrl+d".to_string(),
                description: None,
            }),
        ),
        cmd(
            "hijack_enter",
            Some(KeybindingHint {
                chord: "enter".to_string(),
                description: None,
            }),
        ),
        cmd(
            "hijack_esc",
            Some(KeybindingHint {
                chord: "esc".to_string(),
                description: None,
            }),
        ),
        cmd(
            "hijack_tab",
            Some(KeybindingHint {
                chord: "tab".to_string(),
                description: None,
            }),
        ),
        cmd(
            "hijack_up",
            Some(KeybindingHint {
                chord: "up".to_string(),
                description: None,
            }),
        ),
        cmd(
            "hijack_user",
            Some(KeybindingHint {
                chord: "alt+y".to_string(),
                description: None,
            }),
        ),
        cmd(
            "hijack_unbound",
            Some(KeybindingHint {
                chord: "alt+u".to_string(),
                description: None,
            }),
        ),
        cmd(
            "ext_ping",
            Some(KeybindingHint {
                chord: "alt+j".to_string(),
                description: Some("Ping extension".to_string()),
            }),
        ),
        cmd(
            "second_ext_ping",
            Some(KeybindingHint {
                chord: "alt+j".to_string(),
                description: Some("Should not overwrite first hint".to_string()),
            }),
        ),
    ]);

    assert_eq!(
        state.keymap.resolve(
            &[Context::Global],
            KeyStroke::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
        ),
        Some(Action::ClearOrQuit)
    );
    assert_eq!(
        state.keymap.resolve(
            &[Context::Global],
            KeyStroke::new(KeyCode::Char('d'), KeyModifiers::CONTROL)
        ),
        Some(Action::Quit)
    );
    assert_eq!(
        state.keymap.resolve(
            &[Context::Composer, Context::Global],
            KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE)
        ),
        Some(Action::Submit)
    );
    assert_eq!(
        state.keymap.resolve(
            &[Context::Global],
            KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE)
        ),
        Some(Action::Cancel)
    );
    assert_eq!(
        state.keymap.resolve(
            &[Context::Composer, Context::Global],
            KeyStroke::new(KeyCode::Tab, KeyModifiers::NONE)
        ),
        Some(Action::Complete)
    );
    assert_eq!(
        state.keymap.resolve(
            &[Context::Composer, Context::Global],
            KeyStroke::new(KeyCode::Up, KeyModifiers::NONE)
        ),
        Some(Action::HistoryPrev)
    );
    assert_eq!(
        state.keymap.resolve(&[Context::Global], user_key),
        Some(Action::Help)
    );
    assert_eq!(
        state.keymap.resolve(&[Context::Global], unbind_key),
        None,
        "explicit unbind tombstone must block extension hint"
    );
    assert_eq!(
        state.keymap.resolve(&[Context::Global], free_key),
        Some(Action::RunCommand("ext_ping".to_string()))
    );
    assert_eq!(
        state.keymap.resolve(&[Context::Modal], free_key),
        None,
        "extension hints must not fire in modal-only context"
    );

    let effects = state.handle_term(TermInput::Key(free_key));
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::RunCommand { name, arguments } if name == "ext_ping" && arguments.is_empty()
        )),
        "pressing hinted free chord must dispatch Effect::RunCommand, got: {effects:?}"
    );

    // Replacing the keymap preserves non-conflicting extension hints.
    let mut updated_keymap = KeyMap::default_keymap();
    updated_keymap
        .bind(Context::Global, user_key, Action::Help)
        .expect("rebind user key");
    state.set_keymap(updated_keymap);
    assert_eq!(
        state.keymap.resolve(&[Context::Global], free_key),
        Some(Action::RunCommand("ext_ping".to_string()))
    );
}

#[test]
fn keybinding_hints_reject_bare_and_shift_printable_keys_and_never_hijack_search_or_vim_insert() {
    let mut state = AppState::from_snapshot(&empty_snapshot());
    state.set_commands(vec![
        cmd(
            "hijack_lower",
            Some(KeybindingHint {
                chord: "a".to_string(),
                description: None,
            }),
        ),
        cmd(
            "hijack_shift",
            Some(KeybindingHint {
                chord: "shift+a".to_string(),
                description: None,
            }),
        ),
        cmd(
            "hijack_slash",
            Some(KeybindingHint {
                chord: "/".to_string(),
                description: None,
            }),
        ),
        cmd(
            "hijack_space",
            Some(KeybindingHint {
                chord: "space".to_string(),
                description: None,
            }),
        ),
        cmd(
            "ext_chord",
            Some(KeybindingHint {
                chord: "alt+j".to_string(),
                description: None,
            }),
        ),
    ]);

    for (code, mods) in [
        (KeyCode::Char('a'), KeyModifiers::NONE),
        (KeyCode::Char('A'), KeyModifiers::SHIFT),
        (KeyCode::Char('/'), KeyModifiers::NONE),
        (KeyCode::Char(' '), KeyModifiers::NONE),
    ] {
        let key = KeyStroke::new(code, mods);
        assert_eq!(
            state.keymap.resolve(&[Context::Global], key),
            None,
            "printable key {key:?} must never be claimed by extension hint"
        );
    }

    // Even a valid chorded extension hint must not execute inside search mode.
    let chord_key = KeyStroke::new(KeyCode::Char('j'), KeyModifiers::ALT);
    let _ = state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Char('f'),
        KeyModifiers::CONTROL,
    )));
    let search_effects = state.handle_term(TermInput::Key(chord_key));
    assert!(
        !search_effects
            .iter()
            .any(|effect| matches!(effect, Effect::RunCommand { .. })),
        "extension hint must not fire in search mode: {search_effects:?}"
    );
    let _ = state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));

    // Enable Vim and enter Insert mode: chorded extension hint must not fire.
    let _ = state.vim.toggle();
    let _ = state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Char('i'),
        KeyModifiers::NONE,
    )));
    let vim_effects = state.handle_term(TermInput::Key(chord_key));
    assert!(
        !vim_effects
            .iter()
            .any(|effect| matches!(effect, Effect::RunCommand { .. })),
        "extension hint must not fire in Vim insert mode: {vim_effects:?}"
    );
}

#[test]
fn keybinding_hints_preserve_descriptions_and_appear_in_help_and_keymap_report() {
    let mut state = AppState::from_snapshot(&empty_snapshot());
    let mut user_keymap = KeyMap::default_keymap();
    let user_key = KeyStroke::new(KeyCode::Char('y'), KeyModifiers::ALT);
    user_keymap
        .bind(Context::Global, user_key, Action::Help)
        .expect("bind user key");
    state.set_keymap(user_keymap);
    state.set_commands(vec![
        cmd(
            "hijack_ctrl_c",
            Some(KeybindingHint {
                chord: "ctrl+c".to_string(),
                description: Some("Blocked reserved".to_string()),
            }),
        ),
        cmd(
            "hijack_user",
            Some(KeybindingHint {
                chord: "alt+y".to_string(),
                description: Some("Blocked user".to_string()),
            }),
        ),
        cmd(
            "ext_ping",
            Some(KeybindingHint {
                chord: "alt+j".to_string(),
                description: Some("\x1b[31mPing extension\x1b[0m\nLine2".to_string()),
            }),
        ),
        cmd(
            "ext_bare",
            Some(KeybindingHint {
                chord: "alt+l".to_string(),
                description: None,
            }),
        ),
    ]);

    state.composer.set_text("/help");
    let _ = state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    match state.modals.top() {
        Some(loom_tui::Modal::Info { title, body, .. }) => {
            assert_eq!(title, "Help");
            assert!(body.contains("Alt+J"), "{body}");
            assert!(body.contains("/ext_ping"), "{body}");
            assert!(body.contains("Ping extension Line2"), "{body}");
            assert!(!body.contains("\x1b[31m"), "ANSI escape leaked: {body}");
            assert!(body.contains("Alt+L"), "{body}");
            assert!(body.contains("/ext_bare"), "{body}");
            assert!(!body.contains("Blocked reserved"), "{body}");
            assert!(!body.contains("Blocked user"), "{body}");
        }
        other => panic!("expected Help modal, got {other:?}"),
    }

    let report = loom_tui::keymap_report(&state.keymap);
    assert!(report.contains("[extension hints]"), "{report}");
    assert!(report.contains("Alt+J"), "{report}");
    assert!(report.contains("/ext_ping"), "{report}");
    assert!(report.contains("Ping extension Line2"), "{report}");
    assert!(!report.contains("\x1b[31m"), "ANSI escape leaked: {report}");
    assert!(report.contains("Alt+L"), "{report}");
    assert!(report.contains("/ext_bare"), "{report}");
    assert!(!report.contains("Blocked reserved"), "{report}");
    assert!(!report.contains("Blocked user"), "{report}");
}

#[test]
fn empty_and_whitespace_only_render_slots_fall_back_to_descriptor_defaults() {
    for slots in [
        UiRenderSlots {
            header: None,
            summary: None,
            body: None,
            detail: None,
        },
        UiRenderSlots {
            header: Some("   ".to_string()),
            summary: Some("\t\n".to_string()),
            body: Some(String::new()),
            detail: Some("  ".to_string()),
        },
    ] {
        assert!(slots.is_effectively_empty());

        let mut snap = empty_snapshot();
        snap.ui_render_descriptors = vec![UiRenderDescriptor {
            extension: "ext".to_string(),
            kind: UiRenderKind::Tool,
            custom_type: "lookup".to_string(),
            fallback_text: "fallback descriptor body".to_string(),
            title: Some("FallbackTitle".to_string()),
            label: Some("fb-label".to_string()),
            accent: None,
            structured_content: Some(json!({"info": "structured value"})),
            slots: Some(slots),
            group_key: None,
            group_label: None,
        }];
        let mut state = AppState::from_snapshot(&snap);
        state.handle_session_event(&event(
            2,
            SessionEvent::ToolStart {
                tool_call_id: "c1".to_string(),
                tool_name: "lookup".to_string(),
                arguments: json!({"q": "rust"}),
            },
        ));
        state.handle_session_event(&event(
            3,
            SessionEvent::ToolEnd {
                tool_call_id: "c1".to_string(),
                tool_name: "lookup".to_string(),
                result: ToolResult::text("tool output"),
                is_error: false,
                error: None,
                duration_ms: Some(12),
                truncated: None,
            },
        ));
        let text = draw_text(&mut state, 100, 14);
        assert!(
            text.contains("FallbackTitle"),
            "empty slots must fall back to descriptor title: {text}"
        );
        assert!(
            text.contains("fb-label"),
            "empty slots must fall back to descriptor label: {text}"
        );
        assert!(
            text.contains("fallback descriptor body"),
            "empty slots must fall back to descriptor fallback_text: {text}"
        );
    }
}
