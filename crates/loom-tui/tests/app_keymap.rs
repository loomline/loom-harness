mod app_support;

use app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::InteractionResolution;
use loom_tui::{Action, Context, Effect, KeyStroke, Modal, app::modal_for_interaction};

fn resolution_effect(id: &str, resolution: InteractionResolution) -> Effect {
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

fn approval_state(id: &str) -> loom_tui::AppState {
    let mut state = new_state();
    state.modals.push(modal_for_interaction(&approval(id)));
    state
}

#[test]
fn modal_context_overrides_global_and_composer() {
    // Esc is ModalCancel in modal context, not Global Cancel, while running.
    let mut state = approval_state("int-1");
    state.running = true;
    let effects = press(&mut state, key(KeyCode::Esc));
    assert_eq!(
        effects,
        vec![resolution_effect(
            "int-1",
            InteractionResolution::Denied {
                reason: Some("denied by user".to_string()),
            },
        )]
    );
    assert!(state.modals.is_empty());

    // Enter is ModalConfirm, not Composer Submit, and leaves the composer alone.
    let mut state = new_state();
    state.composer.set_text("draft prompt");
    state.modals.push(modal_for_interaction(&approval("int-1")));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![resolution_effect(
            "int-1",
            InteractionResolution::approved()
        )]
    );
    assert_eq!(state.composer.expanded_text(), "draft prompt");
    assert!(state.modals.is_empty());
}

#[test]
fn modal_context_cancels_on_ctrl_c_and_swallows_unbound_keys() {
    let mut state = new_state();
    state.composer.set_text("keep me");
    state.modals.push(modal_for_interaction(&approval("int-1")));
    let before = state.composer.expanded_text();
    // Unbound keys are swallowed by the modal without leaking to global/composer.
    assert!(press(&mut state, ctrl('q')).is_empty());
    assert!(!state.quit);
    assert!(!state.quit_armed);
    assert_eq!(state.composer.expanded_text(), before);
    assert_eq!(state.modals.len(), 1);

    // Ctrl+C cancels the active modal via ModalCancel without quitting or
    // clearing the composer draft.
    let effects = press(&mut state, ctrl('c'));
    assert_eq!(
        effects,
        vec![resolution_effect(
            "int-1",
            InteractionResolution::Denied {
                reason: Some("denied by user".to_string()),
            },
        )]
    );
    assert!(!state.quit);
    assert!(!state.quit_armed);
    assert_eq!(state.composer.expanded_text(), before);
    assert!(state.modals.is_empty());
}

#[test]
fn palette_decline_falls_through_without_mutating_palette() {
    let mut state = new_state();
    type_text(&mut state, "/");
    assert!(state.palette.is_active());
    let total = state.palette.matches().len();
    assert_eq!(total, 19);
    press(&mut state, key(KeyCode::Down));
    assert_eq!(state.palette.selected_index(), 1);

    // Ctrl+O is not bound in Palette, so the palette handler declines before
    // mutating and the global ToggleTools action runs.
    let effects = press(&mut state, ctrl('o'));
    assert!(effects.is_empty());
    assert!(state.options.tools_expanded);
    assert!(state.palette.is_active());
    assert_eq!(state.palette.matches().len(), total);
    assert_eq!(state.palette.selected_index(), 1);
    assert_eq!(state.composer.expanded_text(), "/");

    // A palette binding is still consumed by the palette context.
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(!state.palette.is_active());
    assert_eq!(state.composer.expanded_text(), "/");
    assert!(state.options.tools_expanded);
}

#[test]
fn palette_decline_alt_enter_falls_through_to_composer_follow_up() {
    let mut state = new_state();
    state.running = true;
    type_text(&mut state, "/mo");
    assert!(state.palette.is_active());
    // Alt+Enter is not a palette binding; composer FollowUp still submits the
    // slash command text after the palette handler declines.
    assert_eq!(
        press(&mut state, alt_enter()),
        vec![Effect::RunCommand {
            name: "mo".to_string(),
            arguments: String::new(),
        }]
    );
    assert_eq!(state.composer.expanded_text(), "");
    assert!(!state.palette.is_active());
    state.running = false;
}

#[test]
fn composer_context_overrides_global_and_tombstone_blocks_fallthrough() {
    let mut state = new_state();
    let x = KeyStroke::char('x');
    state.keymap.bind(Context::Global, x, Action::Help).unwrap();
    state
        .keymap
        .bind(Context::Composer, x, Action::ToggleTools)
        .unwrap();

    assert!(press(&mut state, x).is_empty());
    assert!(state.options.tools_expanded);
    assert!(state.modals.is_empty());
    assert!(state.composer.is_empty());

    // A composer tombstone stops resolution instead of falling back to Global;
    // the key is then offered to the editor as plain text.
    state.keymap.unbind(Context::Composer, x);
    assert!(press(&mut state, x).is_empty());
    assert!(state.modals.is_empty());
    assert_eq!(state.composer.expanded_text(), "x");

    // Removing the tombstone restores the Global binding.
    state.keymap.clear_binding(Context::Composer, x);
    assert!(press(&mut state, x).is_empty());
    assert!(matches!(state.modals.top(), Some(Modal::Info { .. })));
}

#[test]
fn edited_keymap_drives_dispatch_and_explicit_unbind_disables_defaults() {
    let mut state = new_state();
    let ctrl_x = KeyStroke::ctrl('x');
    assert!(press(&mut state, ctrl_x).is_empty());
    assert!(!state.options.thinking_visible);

    state
        .keymap
        .bind(Context::Global, ctrl_x, Action::ToggleThinking)
        .unwrap();
    assert!(press(&mut state, ctrl_x).is_empty());
    assert!(state.options.thinking_visible);

    // Explicitly unbind the default Ctrl+D quit binding.
    state.keymap.unbind(Context::Global, KeyStroke::ctrl('d'));
    assert!(press(&mut state, KeyStroke::ctrl('d')).is_empty());
    assert!(!state.quit);
}
