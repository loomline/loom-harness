mod app_support;

use std::time::{Duration, Instant};

use app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{
    GrantScope, InteractionKind, InteractionResolution, PendingInteraction,
    PermissionModeDescriptor, PermissionModeRisk, UserInputQuestion,
};
use loom_tui::app::{APPROVAL_IDLE_GUARD, modal_for_interaction, modal_for_interaction_at};
use loom_tui::view::{OverlayKind, compose};
use loom_tui::{Effect, Modal, Theme};
use ratatui::layout::Rect;

fn rendered_modal_text(state: &mut loom_tui::AppState) -> String {
    let scene = compose(state, Rect::new(0, 0, 80, 24), &Theme::dark());
    let modal = scene.overlay(OverlayKind::Modal).expect("modal overlay");
    lines_to_text(&modal.lines)
}

#[test]
fn approval_idle_guard_blocks_confirm_keys_until_elapsed_and_allows_deny_and_scroll() {
    let t0 = Instant::now();
    let mut state = new_state();
    state.last_key_input_at = Some(t0);

    let interaction = approval("g-1");
    let modal = modal_for_interaction_at(
        &interaction,
        state.last_key_input_at,
        t0 + Duration::from_millis(200),
    );
    match &modal {
        Modal::Approval { guard_until, .. } => {
            assert_eq!(
                *guard_until,
                Some(t0 + Duration::from_millis(200) + APPROVAL_IDLE_GUARD)
            );
        }
        other => panic!("expected approval modal, got {other:?}"),
    }
    state.modals.push(modal);

    let text = rendered_modal_text(&mut state);
    assert!(
        text.contains("wait 1s"),
        "expected guard hint in footer:\n{text}"
    );

    // Confirm keys are ignored while the guard is active.
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert!(press(&mut state, ch('y')).is_empty());
    assert!(press(&mut state, ch('a')).is_empty());
    assert_eq!(state.modals.len(), 1);

    // Deny still works immediately even while guarded.
    let deny_effects = press(&mut state, key(KeyCode::Esc));
    assert!(matches!(
        deny_effects.as_slice(),
        [Effect::ResolveInteraction {
            resolution: InteractionResolution::Denied { .. },
            ..
        }]
    ));
    assert!(state.modals.is_empty());

    // After the guard expires, Enter approves normally.
    let mut unguarded = new_state();
    unguarded.last_key_input_at = Some(t0);
    let expired = modal_for_interaction_at(
        &interaction,
        unguarded.last_key_input_at,
        t0 + APPROVAL_IDLE_GUARD,
    );
    match &expired {
        Modal::Approval { guard_until, .. } => assert!(guard_until.is_none()),
        other => panic!("expected approval modal, got {other:?}"),
    }
    unguarded.modals.push(expired);
    let effects = press(&mut unguarded, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::ResolveInteraction {
            resolution: InteractionResolution::Approved { grant_scope: None },
            ..
        }]
    ));
}

#[test]
fn approval_scope_selector_filters_by_capability_and_child_and_sends_chosen_scope() {
    let interaction = approval("sc-1").with_scope_options(vec![
        GrantScope::Once,
        GrantScope::Session {
            key: "tool:x".to_string(),
        },
        GrantScope::Persistent {
            rule: "tool:x".to_string(),
            destination: "user".to_string(),
        },
    ]);

    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));
    // Move from Once -> Session.
    press(&mut state, key(KeyCode::Right));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::ResolveInteraction {
            resolution: InteractionResolution::Approved {
                grant_scope: Some(GrantScope::Session { key })
            },
            ..
        }] if key == "tool:x"
    ));

    // Without approval_recorder, Session and Persistent are hidden.
    let mut no_rec = new_state();
    let mut caps = test_capabilities();
    caps.approval_recorder = false;
    no_rec.set_capabilities(caps);
    no_rec.modals.push(modal_for_interaction(&interaction));
    let text = rendered_modal_text(&mut no_rec);
    assert!(text.contains("[ Once ]"), "{text}");
    assert!(text.contains("[ Deny ]"), "{text}");
    assert!(!text.contains("Session ("), "{text}");
    assert!(!text.contains("Always ("), "{text}");

    // Child approvals also filter out Session and Persistent.
    let mut child = new_state();
    child.modals.push(modal_for_interaction(
        &interaction.clone().with_parent_session_id("parent-1"),
    ));
    let child_text = rendered_modal_text(&mut child);
    assert!(child_text.contains("[ Once ]"), "{child_text}");
    assert!(!child_text.contains("Session ("), "{child_text}");
    assert!(!child_text.contains("Always ("), "{child_text}");
}

#[test]
fn permission_mode_risk_tints_composer_border_and_labels_high_risk() {
    let mut state = new_state();
    let mut caps = test_capabilities();
    caps.permission_mode_descriptors = vec![
        PermissionModeDescriptor {
            id: "auto".to_string(),
            label: Some("Auto".to_string()),
            risk: Some(PermissionModeRisk::Medium),
            ..Default::default()
        },
        PermissionModeDescriptor {
            id: "unrestricted".to_string(),
            label: Some("Unrestricted".to_string()),
            risk: Some(PermissionModeRisk::High),
            ..Default::default()
        },
    ];
    state.set_capabilities(caps);
    let theme = Theme::dark();

    state.info.permission_mode = Some("auto".to_string());
    let med_scene = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    let med_top = &med_scene.composer.expect("composer").lines[0];
    assert_eq!(med_top.spans[0].style.fg, theme.warning.fg);

    state.info.permission_mode = Some("unrestricted".to_string());
    let high_scene = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    let high_top = &high_scene.composer.expect("composer").lines[0];
    let high_text: String = high_top.spans.iter().map(|s| s.content.as_ref()).collect();
    assert_eq!(high_top.spans[0].style.fg, theme.error.fg);
    assert!(high_text.contains("Unrestricted"), "{high_text}");
    assert!(high_text.contains("high risk"), "{high_text}");
}

#[test]
fn ask_user_digit_hotkeys_other_row_up_exit_and_descriptions() {
    let interaction = PendingInteraction::new(
        "q-opts",
        InteractionKind::UserInput {
            prompt: "Choose strategy".to_string(),
            options: vec!["fast".to_string(), "safe".to_string()],
            option_descriptions: vec!["skip extra checks".to_string(), "verify all".to_string()],
            multi_select: false,
            questions: Vec::new(),
        },
    );

    // Digit hotkey [2] selects second option immediately when browsing.
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));
    let text = rendered_modal_text(&mut state);
    assert!(text.contains("skip extra checks"), "{text}");
    assert!(text.contains("Other"), "{text}");
    let effects = press(&mut state, ch('2'));
    assert!(matches!(
        effects.as_slice(),
        [Effect::ResolveInteraction {
            resolution: InteractionResolution::Answered { answer },
            ..
        }] if answer == "safe"
    ));

    // Down twice lands on "Other"; Enter focuses composer; typing digits writes them.
    // Pressing Up on the first composer line exits back to "Other".
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));
    press(&mut state, key(KeyCode::Down));
    press(&mut state, key(KeyCode::Down));
    press(&mut state, key(KeyCode::Enter));
    match state.modals.top() {
        Some(Modal::AskUser {
            selected_option, ..
        }) => assert_eq!(*selected_option, None),
        other => panic!("expected ask_user modal, got {other:?}"),
    }
    type_text(&mut state, "42");
    match state.modals.top() {
        Some(Modal::AskUser { composer, .. }) => assert_eq!(composer.expanded_text(), "42"),
        other => panic!("expected ask_user modal, got {other:?}"),
    }
    press(&mut state, key(KeyCode::Up));
    match state.modals.top() {
        Some(Modal::AskUser {
            selected_option, ..
        }) => assert_eq!(*selected_option, Some(2)),
        other => panic!("expected ask_user modal, got {other:?}"),
    }
}

#[test]
fn ask_user_multi_select_toggles_and_submits_json_array() {
    let interaction = PendingInteraction::new(
        "q-multi",
        InteractionKind::UserInput {
            prompt: "Pick features".to_string(),
            options: vec!["a".to_string(), "b".to_string(), "c".to_string()],
            option_descriptions: Vec::new(),
            multi_select: true,
            questions: Vec::new(),
        },
    );
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));

    press(&mut state, ch(' ')); // toggle a
    press(&mut state, ch('3')); // toggle c via digit hotkey
    let text = rendered_modal_text(&mut state);
    assert!(text.contains("[x] [1] a"), "{text}");
    assert!(text.contains("[ ] [2] b"), "{text}");
    assert!(text.contains("[x] [3] c"), "{text}");

    let effects = press(&mut state, key(KeyCode::Enter));
    let Some(Effect::ResolveInteraction {
        resolution: InteractionResolution::Answered { answer },
        ..
    }) = effects.first()
    else {
        panic!("expected answered effect, got {effects:?}");
    };
    let parsed: serde_json::Value = serde_json::from_str(answer).expect("json array answer");
    assert_eq!(parsed, serde_json::json!(["a", "c"]));
}

#[test]
fn ask_user_wizard_steps_review_and_draft_preservation() {
    let interaction = PendingInteraction::new(
        "q-wiz",
        InteractionKind::UserInput {
            prompt: String::new(),
            options: Vec::new(),
            option_descriptions: Vec::new(),
            multi_select: false,
            questions: vec![
                UserInputQuestion {
                    header: "Target".to_string(),
                    prompt: "Select target".to_string(),
                    options: vec!["dev".to_string(), "prod".to_string()],
                    option_descriptions: Vec::new(),
                    multi_select: false,
                },
                UserInputQuestion {
                    header: "Notes".to_string(),
                    prompt: "Any notes?".to_string(),
                    options: Vec::new(),
                    option_descriptions: Vec::new(),
                    multi_select: false,
                },
            ],
        },
    );
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));

    let step1_text = rendered_modal_text(&mut state);
    assert!(step1_text.contains("Question 1/2"), "{step1_text}");
    press(&mut state, ch('2')); // chooses "prod" and advances to step 2

    let step2_text = rendered_modal_text(&mut state);
    assert!(step2_text.contains("Question 2/2"), "{step2_text}");
    type_text(&mut state, "deploy soon");
    press(&mut state, key(KeyCode::Tab)); // advance to Review

    let review_text = rendered_modal_text(&mut state);
    assert!(review_text.contains("Review"), "{review_text}");
    assert!(review_text.contains("prod"), "{review_text}");
    assert!(review_text.contains("deploy soon"), "{review_text}");

    let effects = press(&mut state, key(KeyCode::Enter));
    let Some(Effect::ResolveInteraction {
        resolution: InteractionResolution::Answered { answer },
        ..
    }) = effects.first()
    else {
        panic!("expected answered effect, got {effects:?}");
    };
    let parsed: serde_json::Value = serde_json::from_str(answer).expect("structured wizard JSON");
    assert_eq!(parsed["answers"][0]["answer"], "prod");
    assert_eq!(parsed["answers"][1]["answer"], "deploy soon");
    assert!(state.ask_user_drafts.is_empty());

    // Cancelling preserves unsubmitted draft in recoverable state and empty composer.
    let mut cancel_state = new_state();
    cancel_state
        .modals
        .push(modal_for_interaction(&user_input("q-draft", "Explain")));
    type_text(&mut cancel_state, "unsent notes");
    let _ = press(&mut cancel_state, key(KeyCode::Esc));
    assert_eq!(
        cancel_state
            .ask_user_drafts
            .get("q-draft")
            .map(String::as_str),
        Some("unsent notes")
    );
    assert_eq!(cancel_state.composer.expanded_text(), "unsent notes");
}

#[test]
fn ask_user_wizard_left_right_edit_free_text_while_tab_steps_questions() {
    let interaction = PendingInteraction::new(
        "q-wiz-edit",
        InteractionKind::UserInput {
            prompt: String::new(),
            options: Vec::new(),
            option_descriptions: Vec::new(),
            multi_select: false,
            questions: vec![
                UserInputQuestion {
                    header: "First".to_string(),
                    prompt: "First free-text".to_string(),
                    options: Vec::new(),
                    option_descriptions: Vec::new(),
                    multi_select: false,
                },
                UserInputQuestion {
                    header: "Second".to_string(),
                    prompt: "Second free-text".to_string(),
                    options: Vec::new(),
                    option_descriptions: Vec::new(),
                    multi_select: false,
                },
            ],
        },
    );
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));

    // Type "ac", press Left, insert 'b' -> "abc" on step 0 without switching step.
    type_text(&mut state, "ac");
    press(&mut state, key(KeyCode::Left));
    type_text(&mut state, "b");
    press(&mut state, key(KeyCode::Right));
    type_text(&mut state, "d");
    match state.modals.top() {
        Some(Modal::AskUser {
            wizard: Some(wiz), ..
        }) => {
            assert_eq!(wiz.step, 0);
            assert_eq!(wiz.steps[0].composer.expanded_text(), "abcd");
        }
        other => panic!("expected wizard modal, got {other:?}"),
    }

    // Tab advances to step 1 and BackTab returns to step 0.
    press(&mut state, key(KeyCode::Tab));
    match state.modals.top() {
        Some(Modal::AskUser {
            wizard: Some(wiz), ..
        }) => assert_eq!(wiz.step, 1),
        other => panic!("expected wizard modal, got {other:?}"),
    }
    press(&mut state, key(KeyCode::BackTab));
    match state.modals.top() {
        Some(Modal::AskUser {
            wizard: Some(wiz), ..
        }) => assert_eq!(wiz.step, 0),
        other => panic!("expected wizard modal, got {other:?}"),
    }
}

#[test]
fn ask_user_wizard_multi_select_blocks_empty_confirm_until_selected_or_typed() {
    let interaction = PendingInteraction::new(
        "int-wiz-multi",
        InteractionKind::UserInput {
            prompt: "Pick items".to_string(),
            options: Vec::new(),
            option_descriptions: Vec::new(),
            multi_select: false,
            questions: vec![UserInputQuestion {
                header: "Features".to_string(),
                prompt: "Choose one or more".to_string(),
                options: vec!["Alpha".to_string(), "Beta".to_string()],
                option_descriptions: Vec::new(),
                multi_select: true,
            }],
        },
    );
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));

    // Enter with nothing toggled and empty composer must not advance.
    press(&mut state, key(KeyCode::Enter));
    match state.modals.top() {
        Some(Modal::AskUser {
            wizard: Some(wiz), ..
        }) => assert_eq!(
            wiz.step, 0,
            "empty multi_select confirm must stay on step 0"
        ),
        other => panic!("expected wizard modal, got {other:?}"),
    }

    // Space selects option 0, then Enter advances to the Review step (step 1).
    press(&mut state, key(KeyCode::Char(' ')));
    press(&mut state, key(KeyCode::Enter));
    match state.modals.top() {
        Some(Modal::AskUser {
            wizard: Some(wiz), ..
        }) => assert_eq!(wiz.step, 1, "selected multi_select confirm must advance"),
        other => panic!("expected wizard modal, got {other:?}"),
    }

    // Free-text only in multi_select also allows advancing.
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&interaction));
    type_text(&mut state, "custom choice");
    press(&mut state, key(KeyCode::Enter));
    match state.modals.top() {
        Some(Modal::AskUser {
            wizard: Some(wiz), ..
        }) => assert_eq!(wiz.step, 1, "typed multi_select confirm must advance"),
        other => panic!("expected wizard modal, got {other:?}"),
    }
}
