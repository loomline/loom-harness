mod app_support;

use app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{InteractionResolution, PromptContent, StreamingBehavior};
use loom_tui::app::modal_for_interaction;
use loom_tui::{ApprovalChoice, Effect, KeyStroke, Modal, ModalStack};

fn resolved(id: &str, resolution: InteractionResolution) -> Effect {
    Effect::ResolveInteraction {
        interaction_id: id.to_string(),
        session_id: None,
        invocation_id: None,
        operation_id: None,
        attempt: None,
        argument_digest: None,
        resolution,
    }
}

fn denied(reason: &str) -> InteractionResolution {
    InteractionResolution::Denied {
        reason: Some(reason.to_string()),
    }
}

fn approval_state(id: &str) -> loom_tui::AppState {
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&approval(id)));
    state
}

fn ask_state(id: &str) -> loom_tui::AppState {
    let mut state = new_state();
    state
        .modals
        .push(modal_for_interaction(&user_input(id, "which file?")));
    state
}

#[test]
fn modal_stack_push_pop_top_and_iter() {
    let mut stack = ModalStack::new();
    assert!(stack.is_empty());
    assert_eq!(stack.len(), 0);
    assert!(stack.top().is_none());

    stack.push(modal_for_interaction(&approval("a")));
    stack.push(modal_for_interaction(&approval("b")));
    assert!(!stack.is_empty());
    assert_eq!(stack.len(), 2);
    assert_eq!(stack.as_slice().len(), 2);
    assert_eq!(
        stack
            .top()
            .and_then(Modal::interaction)
            .map(|i| i.id.as_str()),
        Some("b")
    );
    let ids: Vec<&str> = stack
        .iter()
        .filter_map(Modal::interaction)
        .map(|i| i.id.as_str())
        .collect();
    assert_eq!(ids, vec!["a", "b"]);

    assert!(stack.top_mut().is_some());
    assert_eq!(
        stack
            .pop()
            .and_then(|modal| modal.interaction().map(|i| i.id.clone())),
        Some("b".to_string())
    );
    assert_eq!(stack.len(), 1);
    assert!(stack.has_interaction("a"));
    assert!(!stack.has_interaction("b"));
    stack.remove_interaction("missing");
    assert_eq!(stack.len(), 1);
    stack.remove_interaction("a");
    assert!(stack.is_empty());
    assert!(stack.pop().is_none());
}

#[test]
fn modal_stack_retain_clear_and_iter_mut() {
    let mut stack = ModalStack::new();
    stack.push(modal_for_interaction(&approval("a")));
    stack.push(Modal::Info {
        title: "Info".to_string(),
        body: "body".to_string(),
        scroll: 0,
    });
    stack.push(modal_for_interaction(&approval("b")));
    stack.retain(|modal| modal.interaction().is_some());
    assert_eq!(stack.len(), 2);
    for modal in stack.iter_mut() {
        if let Modal::Approval { selected, .. } = modal {
            *selected = ApprovalChoice::Deny;
        }
    }
    for modal in stack.iter() {
        if let Modal::Approval { selected, .. } = modal {
            assert_eq!(*selected, ApprovalChoice::Deny);
        }
    }
    stack.remove_interaction("a");
    assert_eq!(stack.len(), 1);
    stack.clear();
    assert!(stack.is_empty());
}

#[test]
fn modal_for_interaction_builds_matching_modal() {
    let approval_modal = modal_for_interaction(&approval("a"));
    match &approval_modal {
        Modal::Approval {
            interaction,
            selected,
            ..
        } => {
            assert_eq!(interaction.id, "a");
            assert_eq!(*selected, ApprovalChoice::Approve);
        }
        other => panic!("expected approval modal, got {other:?}"),
    }
    assert_eq!(
        approval_modal.interaction().map(|i| i.id.as_str()),
        Some("a")
    );

    let ask_modal = modal_for_interaction(&user_input("b", "question?"));
    match &ask_modal {
        Modal::AskUser {
            interaction,
            composer,
            selected_option,
            ..
        } => {
            assert_eq!(interaction.id, "b");
            assert!(composer.is_empty());
            assert_eq!(*selected_option, None);
        }
        other => panic!("expected ask_user modal, got {other:?}"),
    }

    let options_modal = modal_for_interaction(
        &loom_app_client::PendingInteraction::user_input_with_options(
            "c",
            "Pick one",
            ["alpha", "beta"],
        ),
    );
    match &options_modal {
        Modal::AskUser {
            selected_option, ..
        } => assert_eq!(*selected_option, Some(0)),
        other => panic!("expected ask_user modal, got {other:?}"),
    }
    assert_eq!(ask_modal.interaction().map(|i| i.id.as_str()), Some("b"));

    let info = Modal::Info {
        title: "t".to_string(),
        body: "b".to_string(),
        scroll: 0,
    };
    assert!(info.interaction().is_none());
}

#[test]
fn approval_enter_accepts_default_selection() {
    let mut state = approval_state("int-1");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![resolved("int-1", InteractionResolution::approved())]
    );
    assert!(state.modals.is_empty());
}

#[test]
fn approval_arrows_and_tabs_cycle_with_wrap() {
    let mut state = approval_state("int-1");
    press(&mut state, key(KeyCode::Right));
    match state.modals.top() {
        Some(Modal::Approval { selected, .. }) => {
            assert_eq!(*selected, ApprovalChoice::ApproveAlways)
        }
        other => panic!("expected approval, got {other:?}"),
    }
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![resolved("int-1", InteractionResolution::ApprovedAlways)]
    );

    let mut state = approval_state("int-1");
    // Left from Approve wraps to Deny.
    press(&mut state, key(KeyCode::Left));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(effects, vec![resolved("int-1", denied("denied by user"))]);

    let mut state = approval_state("int-1");
    press(&mut state, key(KeyCode::Tab));
    press(&mut state, key(KeyCode::Tab));
    match state.modals.top() {
        Some(Modal::Approval { selected, .. }) => assert_eq!(*selected, ApprovalChoice::Deny),
        other => panic!("expected approval, got {other:?}"),
    }
    press(&mut state, key(KeyCode::Tab));
    match state.modals.top() {
        Some(Modal::Approval { selected, .. }) => assert_eq!(*selected, ApprovalChoice::Approve),
        other => panic!("expected approval, got {other:?}"),
    }
    press(&mut state, key(KeyCode::BackTab));
    match state.modals.top() {
        Some(Modal::Approval { selected, .. }) => assert_eq!(*selected, ApprovalChoice::Deny),
        other => panic!("expected approval, got {other:?}"),
    }
}

#[test]
fn approval_letter_shortcuts() {
    let mut state = approval_state("int-1");
    assert_eq!(
        press(&mut state, ch('y')),
        vec![resolved("int-1", InteractionResolution::approved())]
    );
    assert!(state.modals.is_empty());

    let mut state = approval_state("int-1");
    assert_eq!(
        press(&mut state, ch('A')),
        vec![resolved("int-1", InteractionResolution::ApprovedAlways)]
    );

    let mut state = approval_state("int-1");
    assert_eq!(
        press(&mut state, ch('n')),
        vec![resolved("int-1", denied("denied by user"))]
    );
}

#[test]
fn approval_esc_denies_and_other_keys_are_ignored() {
    let mut state = approval_state("int-1");
    assert!(press(&mut state, ch('q')).is_empty());
    assert!(press(&mut state, key(KeyCode::PageDown)).is_empty());
    assert!(press(&mut state, alt_enter()).is_empty());
    assert_eq!(state.modals.len(), 1);
    assert!(state.composer.is_empty());

    let effects = press(&mut state, key(KeyCode::Esc));
    assert_eq!(effects, vec![resolved("int-1", denied("denied by user"))]);
    assert!(state.modals.is_empty());
}

#[test]
fn approval_choice_next_prev_wrap() {
    for choice in [
        ApprovalChoice::Approve,
        ApprovalChoice::ApproveAlways,
        ApprovalChoice::Deny,
    ] {
        assert_eq!(choice.next().prev(), choice);
        assert_eq!(choice.prev().next(), choice);
    }
    assert_eq!(
        ApprovalChoice::Approve.next(),
        ApprovalChoice::ApproveAlways
    );
    assert_eq!(ApprovalChoice::ApproveAlways.next(), ApprovalChoice::Deny);
    assert_eq!(ApprovalChoice::Deny.next(), ApprovalChoice::Approve);
    assert_eq!(ApprovalChoice::Approve.prev(), ApprovalChoice::Deny);
}

#[test]
fn ask_user_submits_trimmed_check_and_answers() {
    let mut state = ask_state("int-2");
    type_text(&mut state, "src/lib.rs");
    assert!(state.composer.is_empty());
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![resolved(
            "int-2",
            InteractionResolution::Answered {
                answer: "src/lib.rs".to_string()
            }
        )]
    );
    assert!(state.modals.is_empty());
}

#[test]
fn ask_user_ignores_empty_and_whitespace_answers() {
    let mut state = ask_state("int-2");
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert_eq!(state.modals.len(), 1);
    type_text(&mut state, "   ");
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert_eq!(state.modals.len(), 1);
}

#[test]
fn ask_user_alt_enter_inserts_newline() {
    let mut state = ask_state("int-2");
    type_text(&mut state, "first");
    assert!(press(&mut state, alt_enter()).is_empty());
    type_text(&mut state, "second");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![resolved(
            "int-2",
            InteractionResolution::Answered {
                answer: "first\nsecond".to_string()
            }
        )]
    );
}

#[test]
fn ask_user_options_navigate_and_switch_to_free_text() {
    let interaction = loom_app_client::PendingInteraction::user_input_with_options(
        "int-opt",
        "Pick one",
        ["alpha", "beta"],
    );

    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![resolved(
            "int-opt",
            InteractionResolution::Answered {
                answer: "alpha".to_string()
            }
        )]
    );
    assert!(state.modals.is_empty());

    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));
    assert!(press(&mut state, key(KeyCode::Down)).is_empty());
    match state.modals.top() {
        Some(Modal::AskUser {
            selected_option, ..
        }) => assert_eq!(*selected_option, Some(1)),
        other => panic!("expected ask_user modal, got {other:?}"),
    }
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![resolved(
            "int-opt",
            InteractionResolution::Answered {
                answer: "beta".to_string()
            }
        )]
    );

    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));
    assert!(press(&mut state, key(KeyCode::Down)).is_empty());
    type_text(&mut state, "custom");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![resolved(
            "int-opt",
            InteractionResolution::Answered {
                answer: "custom".to_string()
            }
        )]
    );
}

#[test]
fn ask_user_esc_cancels() {
    let mut state = ask_state("int-2");
    type_text(&mut state, "partial");
    let effects = press(&mut state, key(KeyCode::Esc));
    assert_eq!(effects, vec![resolved("int-2", denied("cancelled"))]);
    assert!(state.modals.is_empty());
}

#[test]
fn ask_user_paste_routes_to_modal_composer() {
    let mut state = ask_state("int-2");
    assert!(
        state
            .handle_term(loom_tui::TermInput::Paste("pasted answer".to_string()))
            .is_empty()
    );
    assert!(state.composer.is_empty());
    match state.modals.top() {
        Some(Modal::AskUser { composer, .. }) => {
            assert_eq!(composer.expanded_text(), "pasted answer");
        }
        other => panic!("expected ask_user modal, got {other:?}"),
    }
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![resolved(
            "int-2",
            InteractionResolution::Answered {
                answer: "pasted answer".to_string()
            }
        )]
    );
}

#[test]
fn ask_user_supports_editing_keys() {
    let mut state = ask_state("int-2");
    type_text(&mut state, "ac");
    press(&mut state, key(KeyCode::Backspace));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![resolved(
            "int-2",
            InteractionResolution::Answered {
                answer: "a".to_string()
            }
        )]
    );
}

#[test]
fn paste_targets_topmost_modal_only() {
    let mut state = new_state();
    state
        .modals
        .push(modal_for_interaction(&user_input("bottom", "bottom?")));
    state.modals.push(Modal::Info {
        title: "Help".to_string(),
        body: "text".to_string(),
        scroll: 0,
    });
    paste(&mut state, "ignored by info");
    match &state.modals.as_slice()[0] {
        Modal::AskUser { composer, .. } => assert!(composer.is_empty()),
        other => panic!("expected ask_user at bottom, got {other:?}"),
    }
    assert!(state.composer.is_empty());

    // Closing info makes ask_user the topmost and paste reaches it.
    press(&mut state, key(KeyCode::Esc));
    paste(&mut state, "answer");
    match state.modals.top() {
        Some(Modal::AskUser { composer, .. }) => {
            assert_eq!(composer.expanded_text(), "answer")
        }
        other => panic!("expected ask_user top, got {other:?}"),
    }
}

#[test]
fn paste_without_modal_goes_to_main_composer() {
    let mut state = new_state();
    paste(&mut state, "hello");
    assert_eq!(state.composer.expanded_text(), "hello");
}

#[test]
fn paste_ignored_by_approval_modal() {
    let mut state = approval_state("int-1");
    paste(&mut state, "ignored");
    assert!(state.composer.is_empty());
    match state.modals.top() {
        Some(Modal::Approval {
            interaction,
            selected,
            ..
        }) => {
            assert_eq!(interaction.id, "int-1");
            assert_eq!(*selected, ApprovalChoice::Approve);
        }
        other => panic!("expected approval, got {other:?}"),
    }
}

#[test]
fn paste_clears_status_hint_and_quit_armed() {
    let mut state = new_state();
    press(&mut state, ctrl('c'));
    assert!(state.quit_armed);
    paste(&mut state, "text");
    assert!(!state.quit_armed);
    assert!(state.status_hint.is_none());
}

#[test]
fn modal_prevents_prompt_submission() {
    let mut state = approval_state("int-1");
    type_text(&mut state, "qqq");
    let effects = press(&mut state, alt_enter());
    assert!(effects.is_empty());
    assert!(state.composer.is_empty());
    assert_eq!(state.modals.len(), 1);
}

#[test]
fn alt_enter_does_not_confirm_approval_or_picker_modes() {
    let mut state = approval_state("int-1");
    assert!(press(&mut state, alt_enter()).is_empty());
    assert_eq!(state.modals.len(), 1);
}

#[test]
fn resize_while_modal_open_updates_state() {
    let mut state = ask_state("int-2");
    state.handle_term(loom_tui::TermInput::Resize {
        width: 40,
        height: 10,
    });
    assert_eq!(state.composer_width(), 36);
}

#[test]
fn modal_enter_effect_submits_prompt_through_main_composer() {
    let mut state = new_state();
    type_text(&mut state, "before");
    state.modals.push(Modal::Info {
        title: "Info".to_string(),
        body: "body".to_string(),
        scroll: 0,
    });
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert!(state.modals.is_empty());
    assert_eq!(state.composer.expanded_text(), "before");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text { text: "before".to_string() }]
    ));
}

#[test]
fn approval_enter_with_control_is_ignored() {
    let mut state = approval_state("int-1");
    let ctrl_enter = KeyStroke::new(KeyCode::Enter, KeyModifiers::CONTROL);
    assert!(press(&mut state, ctrl_enter).is_empty());
    assert_eq!(state.modals.len(), 1);
}

#[test]
fn approval_hides_always_allow_and_ignores_a_without_approval_recorder() {
    let mut state = approval_state("int-1");
    let mut caps = test_capabilities();
    caps.approval_recorder = false;
    state.set_capabilities(caps);

    let scene = loom_tui::view::compose(
        &mut state,
        ratatui::layout::Rect::new(0, 0, 80, 24),
        &loom_tui::Theme::dark(),
    );
    let modal_text = lines_to_text(
        &scene
            .overlay(loom_tui::view::OverlayKind::Modal)
            .unwrap()
            .lines,
    );
    assert!(
        !modal_text.contains("Always allow"),
        "approval modal must hide Always allow when approval_recorder is false:\n{modal_text}"
    );
    assert!(
        !modal_text.contains("a always"),
        "approval hints must omit 'a always' when approval_recorder is false:\n{modal_text}"
    );

    assert!(press(&mut state, ch('a')).is_empty());
    assert_eq!(state.modals.len(), 1);

    // Arrow navigation skips ApproveAlways when approval_recorder is false.
    press(&mut state, key(KeyCode::Right));
    match state.modals.top() {
        Some(Modal::Approval { selected, .. }) => assert_eq!(*selected, ApprovalChoice::Deny),
        other => panic!("expected approval, got {other:?}"),
    }
    press(&mut state, key(KeyCode::Left));
    match state.modals.top() {
        Some(Modal::Approval { selected, .. }) => assert_eq!(*selected, ApprovalChoice::Approve),
        other => panic!("expected approval, got {other:?}"),
    }
}

#[test]
fn approval_modal_scrolls_long_arguments_past_twelfth_line() {
    let mut args = serde_json::Map::new();
    for i in 1..=25 {
        args.insert(
            format!("key{i:02}"),
            serde_json::Value::String(format!("value {i}")),
        );
    }
    let interaction = loom_app_client::PendingInteraction::new(
        "int-long",
        loom_app_client::InteractionKind::ToolApproval {
            call_id: "call-long".to_string(),
            tool_name: "inspect".to_string(),
            arguments: serde_json::Value::Object(args),
            reason: None,
            annotations: Default::default(),
        },
    );
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));
    let area = ratatui::layout::Rect::new(0, 0, 80, 24);
    let theme = loom_tui::Theme::dark();

    let initial = loom_tui::view::compose(&mut state, area, &theme);
    let initial_text = lines_to_text(
        &initial
            .overlay(loom_tui::view::OverlayKind::Modal)
            .unwrap()
            .lines,
    );
    assert!(!initial_text.contains("key25"), "{initial_text}");
    assert!(
        initial_text.contains("lines 1-"),
        "expected scroll indicator in header:\n{initial_text}"
    );

    press(&mut state, key(KeyCode::End));
    let scrolled = loom_tui::view::compose(&mut state, area, &theme);
    let scrolled_text = lines_to_text(
        &scrolled
            .overlay(loom_tui::view::OverlayKind::Modal)
            .unwrap()
            .lines,
    );
    assert!(
        scrolled_text.contains("key25"),
        "expected End to scroll to last argument line:\n{scrolled_text}"
    );

    // Pressing Down past the end stays clamped so a single Up moves up one line.
    press(&mut state, key(KeyCode::Down));
    press(&mut state, key(KeyCode::Down));
    let _ = loom_tui::view::compose(&mut state, area, &theme);
    press(&mut state, key(KeyCode::Up));
    let stepped_up = loom_tui::view::compose(&mut state, area, &theme);
    let stepped_up_text = lines_to_text(
        &stepped_up
            .overlay(loom_tui::view::OverlayKind::Modal)
            .unwrap()
            .lines,
    );
    assert!(
        !stepped_up_text.contains("key25") || !stepped_up_text.contains("}"),
        "expected Up after clamped End to reveal earlier lines:\n{stepped_up_text}"
    );

    // In feedback mode, typing 'j'/'k' edits the feedback text instead of scrolling.
    press(&mut state, ch('f'));
    let before_scroll = match state.modals.top() {
        Some(Modal::Approval { scroll, .. }) => *scroll,
        other => panic!("expected approval, got {other:?}"),
    };
    type_text(&mut state, "jk");
    match state.modals.top() {
        Some(Modal::Approval {
            scroll,
            feedback: Some(composer),
            ..
        }) => {
            assert_eq!(*scroll, before_scroll);
            assert_eq!(composer.expanded_text(), "jk");
        }
        other => panic!("expected approval feedback mode, got {other:?}"),
    }
}

#[test]
fn approval_modal_truncates_large_payload_and_clamps_navigation_scroll() {
    use loom_app_client::{PendingInteraction, SessionEvent};

    let huge_value = "a".repeat(200 * 1024);
    let interaction = PendingInteraction::tool_approval(
        "i-huge",
        "call-huge",
        "write",
        serde_json::json!({"content": huge_value}),
        None,
    );
    let mut state = new_state();
    state.set_viewport(80, 24);
    state.handle_session_event(&event(11, SessionEvent::InteractionPending { interaction }));

    // Navigating to End and past it clamps cleanly without overflowing or formatting unbounded output.
    press(&mut state, key(KeyCode::End));
    let end_scroll = match state.modals.top() {
        Some(Modal::Approval { scroll, .. }) => *scroll,
        other => panic!("expected approval, got {other:?}"),
    };
    assert!(
        end_scroll < 1_500,
        "expected bounded approval arg lines, got scroll {end_scroll}"
    );
    press(&mut state, key(KeyCode::Down));
    match state.modals.top() {
        Some(Modal::Approval { scroll, .. }) => assert_eq!(*scroll, end_scroll),
        other => panic!("expected approval, got {other:?}"),
    }

    let area = ratatui::layout::Rect::new(0, 0, 80, 24);
    let scene = loom_tui::view::compose(&mut state, area, &loom_tui::Theme::dark());
    let text = lines_to_text(
        &scene
            .overlay(loom_tui::view::OverlayKind::Modal)
            .unwrap()
            .lines,
    );
    assert!(
        text.contains("truncated"),
        "expected truncation marker for oversized approval arguments:\n{text}"
    );
}

#[test]
fn approval_modal_populates_and_reuses_cached_args_on_render_and_resize() {
    use loom_app_client::PendingInteraction;

    let huge_value = "x".repeat(128 * 1024);
    let interaction = PendingInteraction::tool_approval(
        "i-cache",
        "call-cache",
        "write",
        serde_json::json!({ "content": huge_value }),
        None,
    );
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));
    let theme = loom_tui::Theme::dark();

    // First compose with zero prior keypresses populates cached_args at width 80.
    let area_80 = ratatui::layout::Rect::new(0, 0, 80, 24);
    let _ = loom_tui::view::compose(&mut state, area_80, &theme);
    let (width_1, ptr_1, len_1) = match state.modals.top() {
        Some(Modal::Approval {
            cached_args: Some((w, lines)),
            ..
        }) => (*w, lines.as_ptr(), lines.len()),
        other => panic!("expected cached_args populated after first render, got {other:?}"),
    };
    assert_eq!(width_1, 72);
    assert!(len_1 > 0);

    // Repeated redraw at the same width reuses the exact same cached Vec allocation.
    let _ = loom_tui::view::compose(&mut state, area_80, &theme);
    let (width_2, ptr_2, len_2) = match state.modals.top() {
        Some(Modal::Approval {
            cached_args: Some((w, lines)),
            ..
        }) => (*w, lines.as_ptr(), lines.len()),
        other => panic!("expected cached_args retained after second render, got {other:?}"),
    };
    assert_eq!((width_2, ptr_2, len_2), (width_1, ptr_1, len_1));

    // Resizing rebuilds cached_args at the new inner modal width.
    let area_50 = ratatui::layout::Rect::new(0, 0, 50, 24);
    let _ = loom_tui::view::compose(&mut state, area_50, &theme);
    let (width_3, len_3) = match state.modals.top() {
        Some(Modal::Approval {
            cached_args: Some((w, lines)),
            ..
        }) => (*w, lines.len()),
        other => panic!("expected cached_args rebuilt after resize, got {other:?}"),
    };
    assert_eq!(width_3, 42);
    assert!(len_3 > len_1);
}

#[test]
fn approval_modal_truncates_multibyte_payload_on_utf8_boundary() {
    use loom_app_client::PendingInteraction;

    // Prefix with 1 ASCII byte so `remaining` inside `BoundedStringWriter`
    // (65536 - 16 - 1 = 65519, 3 mod 4) cuts mid-emoji and exercises the
    // `valid_up_to()` UTF-8 char-boundary trim.
    let multibyte = format!("x{}", "🦀".repeat(20_000));
    let interaction = PendingInteraction::tool_approval(
        "i-utf8",
        "call-utf8",
        "write",
        serde_json::json!({ "content": multibyte }),
        None,
    );
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));
    let area = ratatui::layout::Rect::new(0, 0, 80, 24);
    let _ = loom_tui::view::compose(&mut state, area, &loom_tui::Theme::dark());
    let lines = match state.modals.top() {
        Some(Modal::Approval {
            cached_args: Some((_, lines)),
            ..
        }) => lines,
        other => panic!("expected cached_args populated, got {other:?}"),
    };
    assert_eq!(
        lines.last().map(String::as_str),
        Some("... (arguments truncated)")
    );
}
