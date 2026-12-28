mod app_support;

use app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{
    FileSearchMatch, FileSearchResult, PromptContent, RpcError, SessionEvent, StreamingBehavior,
};
use loom_tui::{AppState, Effect, FILE_SEARCH_DEBOUNCE_TICKS, RpcOutcome, mention_text};

fn found(path: &str, indices: &[usize]) -> FileSearchMatch {
    FileSearchMatch {
        path: path.to_string(),
        score: 10,
        indices: indices.to_vec(),
    }
}

fn result_outcome(
    search_id: &str,
    query: &str,
    matches: Vec<FileSearchMatch>,
    truncated: bool,
) -> RpcOutcome {
    RpcOutcome::FileSearch {
        search_id: search_id.to_string(),
        query: query.to_string(),
        result: Ok(FileSearchResult {
            search_id: search_id.to_string(),
            query: query.to_string(),
            matches,
            truncated,
        }),
    }
}

fn advance_ticks(state: &mut AppState, count: u64) -> Vec<Effect> {
    let mut effects = Vec::new();
    for _ in 0..count {
        effects.extend(state.handle_tick());
    }
    effects
}

fn search_after_debounce(state: &mut AppState) -> Effect {
    let effects = advance_ticks(state, FILE_SEARCH_DEBOUNCE_TICKS);
    effects
        .into_iter()
        .find(|effect| matches!(effect, Effect::FileSearch { .. }))
        .expect("debounced FileSearch effect")
}

#[test]
fn debounce_starts_after_bare_at_clears_and_query_changes_cancel() {
    let mut state = new_state();
    type_text(&mut state, "@");
    assert!(state.file_search.is_open());
    assert_eq!(state.file_search.query(), "");
    assert!(advance_ticks(&mut state, 4).is_empty());
    assert!(!state.file_search.is_loading());

    type_text(&mut state, "ma");
    let id = state
        .file_search
        .active_search_id()
        .expect("search id after query")
        .to_string();
    assert!(advance_ticks(&mut state, 1).is_empty());
    let effect = advance_ticks(&mut state, 1)
        .into_iter()
        .find(|effect| matches!(effect, Effect::FileSearch { .. }))
        .expect("search after debounce");
    assert_eq!(
        effect,
        Effect::FileSearch {
            search_id: id.clone(),
            query: "ma".to_string()
        }
    );

    // A query change cancels the in-flight search and allocates a fresh id.
    let effects = press(&mut state, ch('i'));
    assert!(effects.contains(&Effect::FileSearchCancel {
        search_id: id.clone()
    }));
    assert!(!state.file_search.is_loading());
    let next_id = state
        .file_search
        .active_search_id()
        .expect("next search id")
        .to_string();
    assert_ne!(next_id, id);
    assert!(advance_ticks(&mut state, 1).is_empty());
    let next_effect = advance_ticks(&mut state, 1)
        .into_iter()
        .find(|effect| matches!(effect, Effect::FileSearch { .. }))
        .expect("next search after debounce");
    assert_eq!(
        next_effect,
        Effect::FileSearch {
            search_id: next_id.clone(),
            query: "mai".to_string()
        }
    );

    // Stale results and errors for the old id/query are ignored.
    state.apply_rpc(RpcOutcome::FileSearch {
        search_id: id.clone(),
        query: "ma".to_string(),
        result: Err(rpc_error()),
    });
    state.apply_rpc(result_outcome(
        &id,
        "ma",
        vec![found("stale.rs", &[0, 1])],
        false,
    ));
    assert!(state.file_search.error().is_none());
    assert!(state.file_search.matches().is_empty());
    assert!(state.file_search.is_loading());

    state.apply_rpc(result_outcome(
        &next_id,
        "mai",
        vec![found("src/main.rs", &[0, 1, 4])],
        true,
    ));
    assert_eq!(state.file_search.matches().len(), 1);
    assert!(state.file_search.is_truncated());
    assert!(!state.file_search.is_loading());
}

#[test]
fn navigation_accepts_with_range_replace_preserving_context_and_undo() {
    let mut state = new_state();
    type_text(&mut state, "see @ma x");
    // Move the cursor back to the end of the `@ma` token.
    press(&mut state, key(KeyCode::Left));
    press(&mut state, key(KeyCode::Left));
    let effect = search_after_debounce(&mut state);
    let Effect::FileSearch { search_id, query } = effect else {
        panic!("expected FileSearch");
    };
    state.apply_rpc(result_outcome(
        &search_id,
        &query,
        vec![
            found("src/main.rs", &[0, 1, 4]),
            found("docs/main.md", &[0, 1]),
            found("main.rs", &[0, 1]),
        ],
        false,
    ));

    press(&mut state, key(KeyCode::Down));
    assert_eq!(state.file_search.selected_index(), 1);
    press(&mut state, key(KeyCode::Up));
    assert_eq!(state.file_search.selected_index(), 0);
    press(&mut state, key(KeyCode::Up));
    assert_eq!(state.file_search.selected_index(), 2);

    // Tab accepts the selected (wrapped) match in place of `@ma`.
    let effects = press(&mut state, key(KeyCode::Tab));
    assert!(effects.is_empty());
    let expected = "see @main.rs  x";
    assert_eq!(state.composer.expanded_text(), expected);
    assert_eq!(
        state.composer.cursor(),
        4 + mention_text("main.rs").chars().count()
    );
    assert!(!state.file_search.is_open());
    assert!(state.file_search.matches().is_empty());

    // The replacement is one undo step and restores the original token/cursor.
    press(&mut state, ctrl('z'));
    assert_eq!(state.composer.expanded_text(), "see @ma x");
    assert_eq!(state.composer.cursor(), 7);
}

#[test]
fn enter_accepts_and_submission_sends_plain_mention_text() {
    let mut state = new_state();
    type_text(&mut state, "open @main");
    let effect = search_after_debounce(&mut state);
    let Effect::FileSearch { search_id, query } = effect else {
        panic!("expected FileSearch");
    };
    state.apply_rpc(result_outcome(
        &search_id,
        &query,
        vec![found("crates/loom-tui/src/main.rs", &[17, 18, 19, 20])],
        false,
    ));

    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(effects.is_empty());
    assert_eq!(
        state.composer.expanded_text(),
        "open @crates/loom-tui/src/main.rs "
    );
    assert!(!state.file_search.is_open());

    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text {
            text: "open @crates/loom-tui/src/main.rs ".to_string()
        }]
    ));
    assert!(state.composer.is_empty());
}

#[test]
fn submit_clears_open_search_and_sends_normal_text() {
    let mut state = new_state();
    type_text(&mut state, "@missing");
    let effect = search_after_debounce(&mut state);
    let Effect::FileSearch { search_id, query } = effect else {
        panic!("expected FileSearch");
    };
    state.apply_rpc(result_outcome(&search_id, &query, Vec::new(), false));
    assert!(state.file_search.is_open());

    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text { text: "@missing".to_string() }]
    ));
    assert!(!state.file_search.is_open());
    assert!(state.composer.is_empty());
}

#[test]
fn esc_dismisses_without_cancelling_running_turn_even_without_matches() {
    let mut state = new_state();
    state.running = true;
    type_text(&mut state, "@zed");
    let _ = search_after_debounce(&mut state);
    let effects = press(&mut state, key(KeyCode::Esc));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::FileSearchCancel { .. }))
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Cancel))
    );
    assert!(!state.file_search.is_open());
    assert!(state.running);
    assert_eq!(state.composer.expanded_text(), "@zed");

    // Typing a different query reopens; dismissal suppresses only the same token.
    let effects = press(&mut state, ch('z'));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Cancel))
    );
    assert!(state.file_search.is_open());
    assert_eq!(state.file_search.query(), "zedz");

    // An open search with matches also consumes Esc instead of cancelling.
    let effect = search_after_debounce(&mut state);
    let Effect::FileSearch { search_id, query } = effect else {
        panic!("expected FileSearch");
    };
    state.apply_rpc(result_outcome(
        &search_id,
        &query,
        vec![found("zed.rs", &[0, 1])],
        false,
    ));
    let effects = press(&mut state, key(KeyCode::Esc));
    assert!(effects.is_empty());
    assert!(!state.file_search.is_open());
    assert!(state.running);
}

#[test]
fn errors_stay_in_popup_and_do_not_spam_transcript() {
    let mut state = new_state();
    type_text(&mut state, "@src");
    let effect = search_after_debounce(&mut state);
    let Effect::FileSearch { search_id, query } = effect else {
        panic!("expected FileSearch");
    };
    let before = render(&mut state);
    state.apply_rpc(RpcOutcome::FileSearch {
        search_id,
        query,
        result: Err(loom_app_client::ClientError::Rpc(RpcError::new(
            -32000,
            "workspace is not configured",
        ))),
    });
    assert_eq!(
        state.file_search.error(),
        Some("rpc error (-32000): workspace is not configured")
    );
    assert!(state.file_search.matches().is_empty());
    assert!(!state.file_search.is_loading());
    assert!(state.status_hint.is_none());
    let after = render(&mut state);
    assert_eq!(before, after);
    assert!(!after.contains("workspace is not configured"));
}

#[test]
fn modal_focus_and_interaction_pending_clear_file_search() {
    let mut state = new_state();
    type_text(&mut state, "@ma");
    let effect = search_after_debounce(&mut state);
    assert!(matches!(effect, Effect::FileSearch { .. }));
    assert!(state.file_search.is_open());

    state
        .modals
        .push(loom_tui::app::modal_for_interaction(&approval("int-1")));
    let effects = press(&mut state, key(KeyCode::Right));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::FileSearchCancel { .. }))
    );
    assert!(!state.file_search.is_open());
    assert!(state.file_search.matches().is_empty());

    let mut state = new_state();
    type_text(&mut state, "@ma");
    let _ = search_after_debounce(&mut state);
    let effects = state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: user_input("int-2", "Continue?"),
        },
    ));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::FileSearchCancel { .. }))
    );
    assert!(!state.file_search.is_open());
    assert!(!state.modals.is_empty());
}

#[test]
fn direct_state_error_and_unicode_detection_smoke() {
    let mut state = new_state();
    type_text(&mut state, "café @日本");
    assert!(state.file_search.is_open());
    assert_eq!(state.file_search.query(), "日本");
    let effect = search_after_debounce(&mut state);
    assert_eq!(
        effect,
        Effect::FileSearch {
            search_id: state
                .file_search
                .active_search_id()
                .expect("id")
                .to_string(),
            query: "日本".to_string()
        }
    );
    press(&mut state, ch(' '));
    assert!(!state.file_search.is_open());
}

#[test]
fn unified_mention_selection_stays_aligned_when_async_file_results_arrive() {
    use loom_app_client::{TriggerGroup, TriggerItem, TriggerKind};

    let mut state = new_state();
    state.triggers.set_groups(vec![TriggerGroup {
        prefix: "@".to_string(),
        kind: TriggerKind::Profile,
        title: "Profiles".to_string(),
        items: vec![TriggerItem {
            kind: TriggerKind::Profile,
            id: "review".to_string(),
            label: "review".to_string(),
            insert_text: "@review ".to_string(),
            description: "Review profile".to_string(),
            disambiguator: None,
            color: None,
            group: None,
        }],
    }]);

    type_text(&mut state, "@r");
    let Effect::FileSearch { search_id, query } = search_after_debounce(&mut state) else {
        panic!("expected FileSearch");
    };
    state.apply_rpc(result_outcome(
        &search_id,
        &query,
        vec![
            found("src/router.rs", &[4]),
            found("src/runner.rs", &[4]),
            found("src/render.rs", &[4]),
        ],
        false,
    ));
    // Move selection to the last file match (index 3 = 1 trigger + 2nd file index).
    press(&mut state, key(KeyCode::Down));
    press(&mut state, key(KeyCode::Down));
    press(&mut state, key(KeyCode::Down));
    assert_eq!(state.triggers.selected_index(), 3);
    assert_eq!(state.file_search.selected_index(), 2);

    // Newer result shrinks the list; selection must clamp in bounds and stay aligned.
    press(&mut state, ch('u'));
    let Effect::FileSearch { search_id, query } = search_after_debounce(&mut state) else {
        panic!("expected FileSearch");
    };
    state.apply_rpc(result_outcome(
        &search_id,
        &query,
        vec![found("src/runner.rs", &[4, 5])],
        false,
    ));
    assert_eq!(state.triggers.selected_index(), 0);
    assert_eq!(state.file_search.selected_index(), 0);

    // File-only popup keeps file selection synced via unified navigation.
    state.triggers.set_groups(Vec::new());
    state.triggers.reset();
    state.composer.set_text("@ma");
    let _ = state.sync_file_search();
    let Effect::FileSearch { search_id, query } = search_after_debounce(&mut state) else {
        panic!("expected FileSearch");
    };
    state.apply_rpc(result_outcome(
        &search_id,
        &query,
        vec![found("a.rs", &[]), found("b.rs", &[])],
        false,
    ));
    press(&mut state, key(KeyCode::Down));
    assert_eq!(state.triggers.selected_index(), 1);
    assert_eq!(state.file_search.selected_index(), 1);
    state.apply_rpc(result_outcome(
        &search_id,
        &query,
        vec![found("a.rs", &[])],
        false,
    ));
    assert_eq!(state.triggers.selected_index(), 0);
    assert_eq!(state.file_search.selected_index(), 0);
}
