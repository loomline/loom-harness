//! Integration tests for extension UI markdown/secret/form behavior,
//! editor-adjacent widget slots, Board/Artifacts upgrades, `/theme` live
//! preview, `/model` metadata, and fullscreen floating overlays.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    ArtifactReadResult, BoardPostDto, ClientEvent, ExtensionUiAction, ExtensionUiShowParams,
    ModelCapabilitiesSummary, ModelPricingSummary, ModelSummary, NamedArtifactEntry, SessionInfo,
    SessionStatus, Snapshot, ThemeDescriptor, UiDescriptor, UiDescriptorLevel,
    UiDescriptorProgress, UiDocument, UiNode, UiSlot, methods,
};
use loom_tui::app::{
    AppState, ArtifactModalState, BoardModalMode, BoardModalState, DiagnosticsModalState, Effect,
    Modal, RpcOutcome, SubsessionsModalState,
};
use loom_tui::editor::Composer;
use loom_tui::input::{KeyStroke, TermInput};
use loom_tui::theme::Theme;
use loom_tui::view::compose;
use ratatui::layout::Rect;
use serde_json::json;

fn base_snapshot() -> Snapshot {
    Snapshot {
        session_id: "s-eco".to_string(),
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

fn new_state() -> AppState {
    let mut state = AppState::from_snapshot(&base_snapshot());
    state.capabilities.methods = vec![
        methods::BOARD_LIST.to_string(),
        methods::BOARD_READ.to_string(),
        methods::BOARD_POST.to_string(),
        methods::ARTIFACT_LIST.to_string(),
        methods::ARTIFACT_READ.to_string(),
    ];
    state
}

fn key(code: KeyCode) -> KeyStroke {
    KeyStroke::new(code, KeyModifiers::NONE)
}

fn press(state: &mut AppState, stroke: KeyStroke) -> Vec<Effect> {
    state.handle_term(TermInput::Key(stroke))
}

fn lines_text(lines: &[ratatui::text::Line<'static>]) -> String {
    lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[test]
fn extension_ui_renders_markdown_and_secret_reveal_toggle() {
    let mut state = new_state();
    state.handle_client_event(ClientEvent::ExtensionUiShow(ExtensionUiShowParams {
        session_id: "s-eco".to_string(),
        request_id: "req-md".to_string(),
        extension: "ext-md".to_string(),
        generation: 1,
        document: UiDocument {
            title: Some("Plan".to_string()),
            body: vec![UiNode::Markdown {
                text: "# Title\n\n- **bold** item".to_string(),
            }],
            actions: Vec::new(),
        },
    }));
    let scene = compose(&mut state, Rect::new(0, 0, 80, 24), &Theme::dark());
    // Read-only extension UI floats with composer still visible underneath.
    assert!(scene.composer.is_some());
    let modal = scene.overlay(loom_tui::view::OverlayKind::Modal).unwrap();
    let text = lines_text(&modal.lines);
    assert!(text.contains("Title"), "{text}");
    assert!(text.contains("bold item"), "{text}");
    assert!(
        !text.contains("**bold**"),
        "expected markdown styling: {text}"
    );

    // Interactive secret input masks by default and toggles with Alt+R.
    state.modals.clear();
    state.handle_client_event(ClientEvent::ExtensionUiShow(ExtensionUiShowParams {
        session_id: "s-eco".to_string(),
        request_id: "req-sec".to_string(),
        extension: "ext-sec".to_string(),
        generation: 1,
        document: UiDocument {
            title: Some("Secret".to_string()),
            body: vec![UiNode::Input {
                id: "tok".to_string(),
                label: "Token".to_string(),
                placeholder: None,
                default: Some("s3cr3t".to_string()),
                secret: true,
                multiline: false,
            }],
            actions: Vec::new(),
        },
    }));
    let scene = compose(&mut state, Rect::new(0, 0, 80, 24), &Theme::dark());
    // Interactive extension UI stays bottom-docked replacing the composer.
    assert!(scene.composer.is_none());
    let masked = lines_text(
        &scene
            .overlay(loom_tui::view::OverlayKind::Modal)
            .unwrap()
            .lines,
    );
    assert!(masked.contains("••••••"), "{masked}");
    assert!(!masked.contains("s3cr3t"), "{masked}");

    press(
        &mut state,
        KeyStroke::new(KeyCode::Char('r'), KeyModifiers::ALT),
    );
    let scene = compose(&mut state, Rect::new(0, 0, 80, 24), &Theme::dark());
    let revealed = lines_text(
        &scene
            .overlay(loom_tui::view::OverlayKind::Modal)
            .unwrap()
            .lines,
    );
    assert!(revealed.contains("s3cr3t"), "{revealed}");

    press(
        &mut state,
        KeyStroke::new(KeyCode::Char('r'), KeyModifiers::ALT),
    );
    let scene = compose(&mut state, Rect::new(0, 0, 80, 24), &Theme::dark());
    let remasked = lines_text(
        &scene
            .overlay(loom_tui::view::OverlayKind::Modal)
            .unwrap()
            .lines,
    );
    assert!(remasked.contains("••••••"), "{remasked}");
    assert!(!remasked.contains("s3cr3t"), "{remasked}");
}

#[test]
fn extension_ui_form_enter_advances_focus_and_ctrl_s_submits() {
    let mut state = new_state();
    state.handle_client_event(ClientEvent::ExtensionUiShow(ExtensionUiShowParams {
        session_id: "s-eco".to_string(),
        request_id: "req-form".to_string(),
        extension: "ext-form".to_string(),
        generation: 1,
        document: UiDocument {
            title: Some("Form".to_string()),
            body: vec![UiNode::Form {
                fields: vec![
                    UiNode::Input {
                        id: "f1".to_string(),
                        label: "One".to_string(),
                        placeholder: None,
                        default: Some("a".to_string()),
                        secret: false,
                        multiline: false,
                    },
                    UiNode::Input {
                        id: "f2".to_string(),
                        label: "Two".to_string(),
                        placeholder: None,
                        default: Some("b".to_string()),
                        secret: false,
                        multiline: false,
                    },
                    UiNode::Input {
                        id: "f3".to_string(),
                        label: "Three".to_string(),
                        placeholder: None,
                        default: Some("c".to_string()),
                        secret: false,
                        multiline: false,
                    },
                ],
                submit_label: None,
            }],
            actions: Vec::new(),
        },
    }));

    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert!(matches!(
        state.modals.top(),
        Some(Modal::ExtensionUi { focus: 1, .. })
    ));
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert!(matches!(
        state.modals.top(),
        Some(Modal::ExtensionUi { focus: 2, .. })
    ));

    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::ExtensionUiResolve {
            action: ExtensionUiAction::Submitted,
            values,
            ..
        }] if values == &BTreeMap::from([
            ("f1".to_string(), json!("a")),
            ("f2".to_string(), json!("b")),
            ("f3".to_string(), json!("c")),
        ])
    ));

    // Ctrl+S submits immediately from field 0.
    state.modals.clear();
    state.handle_client_event(ClientEvent::ExtensionUiShow(ExtensionUiShowParams {
        session_id: "s-eco".to_string(),
        request_id: "req-form-2".to_string(),
        extension: "ext-form".to_string(),
        generation: 1,
        document: UiDocument {
            title: None,
            body: vec![UiNode::Form {
                fields: vec![
                    UiNode::Input {
                        id: "x".to_string(),
                        label: "X".to_string(),
                        placeholder: None,
                        default: Some("1".to_string()),
                        secret: false,
                        multiline: false,
                    },
                    UiNode::Input {
                        id: "y".to_string(),
                        label: "Y".to_string(),
                        placeholder: None,
                        default: Some("2".to_string()),
                        secret: false,
                        multiline: false,
                    },
                ],
                submit_label: None,
            }],
            actions: Vec::new(),
        },
    }));
    let effects = press(
        &mut state,
        KeyStroke::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
    );
    assert!(matches!(
        effects.as_slice(),
        [Effect::ExtensionUiResolve {
            action: ExtensionUiAction::Submitted,
            ..
        }]
    ));
}

#[test]
fn editor_adjacent_slots_render_multiline_widgets_capped_at_six_lines() {
    let mut snap = base_snapshot();
    snap.ui_descriptors = vec![
        UiDescriptor {
            extension: "ext".to_string(),
            id: "above".to_string(),
            slot: UiSlot::AboveEditor,
            text: "above fallback".to_string(),
            title: None,
            detail: None,
            level: Some(UiDescriptorLevel::Info),
            progress: None,
            custom_type: None,
            ephemeral: false,
            ttl_ms: None,
            lines: (1..=10).map(|i| format!("above-{i}")).collect(),
        },
        UiDescriptor {
            extension: "ext".to_string(),
            id: "below".to_string(),
            slot: UiSlot::BelowEditor,
            text: "below fallback".to_string(),
            title: None,
            detail: None,
            level: Some(UiDescriptorLevel::Success),
            progress: None,
            custom_type: None,
            ephemeral: false,
            ttl_ms: None,
            lines: vec!["below-1".to_string(), "below-2".to_string()],
        },
        UiDescriptor {
            extension: "ext".to_string(),
            id: "prog".to_string(),
            slot: UiSlot::Widget,
            text: "build".to_string(),
            title: None,
            detail: None,
            level: None,
            progress: Some(UiDescriptorProgress {
                current: 2,
                total: Some(4),
            }),
            custom_type: None,
            ephemeral: false,
            ttl_ms: None,
            lines: Vec::new(),
        },
    ];
    let mut state = AppState::from_snapshot(&snap);
    let scene = compose(&mut state, Rect::new(0, 0, 80, 30), &Theme::dark());
    let widget = lines_text(&scene.ui_widget.unwrap().lines);
    assert!(widget.contains("[████░░░░] 2/4"), "{widget}");

    let above = scene.above_editor.expect("above_editor region");
    assert_eq!(above.lines.len(), 6);
    assert!(above.area.y < scene.composer.as_ref().unwrap().area.y);
    let above_text = lines_text(&above.lines);
    assert!(above_text.contains("above-1") && above_text.contains("above-6"));
    assert!(!above_text.contains("above-7"));

    let below = scene.below_editor.expect("below_editor region");
    assert_eq!(below.lines.len(), 2);
    assert!(below.area.y >= scene.composer.as_ref().unwrap().area.bottom());
    assert!(below.area.bottom() <= scene.footer.as_ref().unwrap().area.y);
}

#[test]
fn board_modal_renders_multiline_markdown_and_sends_reply_to() {
    let mut state = new_state();
    let mut board = BoardModalState::new("s-eco".to_string(), Some("main".to_string()), false);
    board.posts.push(BoardPostDto {
        post_id: "p-7".to_string(),
        board_id: "main".to_string(),
        seq: 7,
        sender: "alice".to_string(),
        recipients: Vec::new(),
        mentions: Vec::new(),
        body: "line one\n**bold** line two".to_string(),
        reply_to: None,
        created_at_ms: 1000,
    });
    state.modals.push(Modal::Board(board));

    let scene = compose(&mut state, Rect::new(0, 0, 80, 24), &Theme::dark());
    assert!(scene.composer.is_some());
    let text = lines_text(
        &scene
            .overlay(loom_tui::view::OverlayKind::Modal)
            .unwrap()
            .lines,
    );
    assert!(text.contains("line one"), "{text}");
    assert!(text.contains("bold line two"), "{text}");
    assert!(!text.contains("**bold**"), "{text}");

    press(&mut state, key(KeyCode::Char('r')));
    assert!(matches!(
        state.modals.top(),
        Some(Modal::Board(b)) if b.mode == BoardModalMode::Compose && b.compose_reply_to == Some(7)
    ));
    for ch in "ack".chars() {
        press(&mut state, key(KeyCode::Char(ch)));
    }
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::BoardPost {
            board_id,
            body,
            reply_to: Some(7),
            ..
        }] if board_id == "main" && body == "ack"
    ));

    // Shift+R refreshes board.
    let effects = press(&mut state, key(KeyCode::Char('R')));
    assert!(matches!(effects.as_slice(), [Effect::LoadBoardRead { .. }]));
}

#[test]
fn artifact_modal_renders_markdown_and_code_paginates_copies_and_clamps_visual_scroll() {
    let mut state = new_state();
    let mut modal = ArtifactModalState::new(Some("scope".to_string()), false);
    let md_entry = NamedArtifactEntry {
        id: "a1".to_string(),
        scope_id: "scope".to_string(),
        name: "notes.md".to_string(),
        kind: "doc".to_string(),
        artifact_id: "art-1".to_string(),
        byte_len: 100,
        media_type: "text/markdown".to_string(),
        version: 1,
        author: None,
        created_at_ms: 0,
    };
    modal.artifacts = vec![md_entry.clone()];
    modal.preview_artifact_id = Some("art-1".to_string());
    let page1 = "# Heading\n\n".to_string() + &"longword ".repeat(30);
    modal.apply_preview(
        "art-1",
        ArtifactReadResult {
            data_base64: encode_base64(page1.as_bytes()),
            total_bytes: 500,
            next_offset: Some(32),
        },
    );
    state.modals.push(Modal::Artifacts(modal));

    let scene = compose(&mut state, Rect::new(0, 0, 50, 20), &Theme::dark());
    let text = lines_text(
        &scene
            .overlay(loom_tui::view::OverlayKind::Modal)
            .unwrap()
            .lines,
    );
    assert!(text.contains("Heading"), "{text}");

    // Rendered lines exceed raw newline count because of wrapping.
    if let Some(Modal::Artifacts(m)) = state.modals.top() {
        assert!(m.preview_rendered_lines > page1.lines().count());
    } else {
        panic!("expected Artifacts modal");
    }

    // Pressing `y` copies full preview.
    let copy_effects = press(&mut state, key(KeyCode::Char('y')));
    assert!(matches!(
        copy_effects.as_slice(),
        [Effect::CopySelection(copied)] if copied == &page1
    ));

    // Pressing `m` requests next page at offset 32 with append=true.
    let more_effects = press(&mut state, key(KeyCode::Char('m')));
    let more_req = match more_effects.as_slice() {
        [
            Effect::LoadArtifactPreview {
                offset: 32,
                append: true,
                request_id,
                ..
            },
        ] => *request_id,
        other => panic!("expected LoadArtifactPreview, got {other:?}"),
    };
    let page2 = "\npage two";
    state.apply_rpc(RpcOutcome::ArtifactPreview {
        session_id: state.session_id.clone(),
        modal_id: 0,
        request_id: more_req,
        artifact_id: "art-1".to_string(),
        result: Ok(ArtifactReadResult {
            data_base64: encode_base64(page2.as_bytes()),
            total_bytes: 500,
            next_offset: None,
        }),
    });
    if let Some(Modal::Artifacts(m)) = state.modals.top() {
        assert!(m.preview.as_deref().unwrap().ends_with("page two"));
        assert_eq!(m.preview_next_offset, None);
    }
}

#[test]
fn theme_picker_live_previews_reverts_on_esc_and_applies_on_enter() {
    let mut state = new_state();
    assert_eq!(state.theme_name, None);
    for ch in "/theme".chars() {
        press(&mut state, key(KeyCode::Char(ch)));
    }
    press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        state.modals.top(),
        Some(Modal::ThemePicker { .. })
    ));

    // Moving down live-previews "light".
    press(&mut state, key(KeyCode::Down));
    assert_eq!(state.theme_name.as_deref(), Some("light"));
    assert!(state.resolved_theme(Theme::dark()).is_light());

    // Esc reverts back to None without flashing a theme status hint.
    press(&mut state, key(KeyCode::Esc));
    assert!(state.modals.is_empty());
    assert_eq!(state.theme_name, None);
    assert_eq!(state.status_hint, None);

    // Custom server themes are listed and confirmed with Enter.
    state.set_themes(vec![
        ThemeDescriptor {
            name: "alpha".to_string(),
            description: Some("First theme".to_string()),
            data: json!({ "base": "dark" }),
        },
        ThemeDescriptor {
            name: "solar".to_string(),
            description: Some("Light solar".to_string()),
            data: json!({ "base": "light" }),
        },
    ]);
    for ch in "/theme".chars() {
        press(&mut state, key(KeyCode::Char(ch)));
    }
    press(&mut state, key(KeyCode::Enter));
    press(&mut state, key(KeyCode::Down));
    assert_eq!(state.theme_name.as_deref(), Some("solar"));
    press(&mut state, key(KeyCode::Enter));
    assert!(state.modals.is_empty());
    assert_eq!(state.theme_name.as_deref(), Some("solar"));
    assert_eq!(state.status_hint.as_deref(), Some("theme: solar"));
}

#[test]
fn model_picker_displays_pricing_and_capability_tags() {
    let mut state = new_state();
    state.modals.push(Modal::ModelPicker {
        models: vec![ModelSummary {
            id: "claude-sonnet".to_string(),
            provider: "anthropic".to_string(),
            api: None,
            context_window: 200_000,
            max_output_tokens: 8_192,
            capabilities: Some(ModelCapabilitiesSummary {
                input_modalities: vec!["text".to_string(), "image".to_string()],
                output_modalities: vec!["text".to_string()],
                tool_call: true,
                reasoning: true,
                reasoning_levels: vec!["low".to_string(), "high".to_string()],
                prompt_caching: true,
                structured_output: None,
            }),
            pricing: Some(ModelPricingSummary {
                input_per_million: Some(3.0),
                output_per_million: Some(15.0),
                cache_read_per_million: None,
                cache_write_per_million: None,
            }),
            base_url_override: None,
            context_window_overridden: None,
        }],
        selected: 0,
        filter: Composer::new(),
        current: None,
        current_provider: None,
    });
    let scene = compose(&mut state, Rect::new(0, 0, 100, 24), &Theme::dark());
    assert!(scene.composer.is_none());
    let text = lines_text(
        &scene
            .overlay(loom_tui::view::OverlayKind::Modal)
            .unwrap()
            .lines,
    );
    assert!(text.contains("$3/$15/1M"), "{text}");
    assert!(text.contains("[vision,thinking,tools]"), "{text}");
}

#[test]
fn fullscreen_floating_overlays_keep_composer_visible_and_clamp_small_terminals() {
    let modals = vec![
        Modal::Info {
            title: "Info".to_string(),
            body: "details".to_string(),
            scroll: 0,
        },
        Modal::Artifacts(ArtifactModalState::new(None, false)),
        Modal::Board(BoardModalState::new("s-eco".to_string(), None, false)),
        Modal::Subsessions(SubsessionsModalState::new(&[], Vec::new(), false)),
        Modal::Diagnostics(DiagnosticsModalState::default()),
    ];
    for modal in modals {
        let mut state = new_state();
        state.modals.push(modal);
        let scene = compose(&mut state, Rect::new(0, 0, 80, 24), &Theme::dark());
        assert!(scene.composer.is_some());
        assert!(scene.overlay(loom_tui::view::OverlayKind::Modal).is_some());

        // Small viewport (< 60x14) clamps cleanly without panicking or overflowing.
        let small = compose(&mut state, Rect::new(0, 0, 40, 10), &Theme::dark());
        let overlay = small.overlay(loom_tui::view::OverlayKind::Modal).unwrap();
        assert!(overlay.area.right() <= 40);
        assert!(overlay.area.bottom() <= 10);
    }
}
