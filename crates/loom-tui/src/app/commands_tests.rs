use super::*;
use crate::editor::Atom;
use crate::input_prefix::InputPrefixSpec;
use loom_app_client::{SessionInfo, SessionStatus, Snapshot};

fn test_state() -> AppState {
    let snapshot = Snapshot {
        session_id: "sess-1".to_string(),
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
    };
    let mut state = AppState::from_snapshot(&snapshot);
    state.input_prefixes = vec![
        InputPrefixSpec::new("!", "shell", "shell"),
        InputPrefixSpec::new("!!", "shell_raw", "shell raw"),
    ];
    state
}

#[test]
fn large_paste_starting_with_slash_or_prefix_submits_as_literal_prompt() {
    let mut state = test_state();
    let slash_paste = "/help\nline2\nline3\nline4\nline5";
    state.composer.insert_str(slash_paste);
    let effects = state.submit(false);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt { content, .. }]
            if matches!(content.as_slice(), [PromptContent::Text { text }] if text == slash_paste)
    ));
    assert!(state.modals.is_empty());

    let mut state = test_state();
    let prefix_paste = "!uname -a\nline2\nline3\nline4\nline5";
    state.composer.insert_str(prefix_paste);
    let effects = state.submit(false);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt { content, .. }]
            if matches!(content.as_slice(), [PromptContent::Text { text }] if text == prefix_paste)
    ));

    // Leading slash typed before a paste block that supplies the command name stays literal.
    let mut state = test_state();
    state.composer.insert_str("/");
    state
        .composer
        .insert_str("help\nline2\nline3\nline4\nline5");
    let effects = state.submit(false);
    assert!(matches!(effects.as_slice(), [Effect::Prompt { .. }]));
    assert!(state.modals.is_empty());

    // A multi-char input prefix formed only by joining typed text with a paste stays literal.
    let mut state = test_state();
    state.composer.insert_str("!");
    state
        .composer
        .insert_str("!echo hi\nline2\nline3\nline4\nline5");
    // Ensure single `!` also does not split across a leading paste forming `!!`.
    state.input_prefixes = vec![InputPrefixSpec::new("!!", "shell_raw", "shell raw")];
    let effects = state.submit(false);
    assert!(matches!(effects.as_slice(), [Effect::Prompt { .. }]));
}

#[test]
fn typed_slash_and_input_prefix_with_later_paste_still_dispatch() {
    let mut state = test_state();
    state.composer.insert_str("/deploy ");
    state
        .composer
        .insert_str("line1\nline2\nline3\nline4\nline5");
    let mut caps = loom_app_client::ServerCapabilities::default();
    caps.methods.push(methods::COMMAND_RUN.to_string());
    state.set_capabilities(caps);
    let effects = state.submit(false);
    assert_eq!(
        effects,
        vec![Effect::RunCommand {
            name: "deploy".to_string(),
            arguments: "line1\nline2\nline3\nline4\nline5".to_string(),
        }]
    );

    let mut state = test_state();
    state.composer.insert_str("! ");
    state
        .composer
        .insert_str("echo 1\necho 2\necho 3\necho 4\necho 5");
    let effects = state.submit(false);
    assert_eq!(
        effects,
        vec![Effect::RunCommand {
            name: "shell".to_string(),
            arguments: "echo 1\necho 2\necho 3\necho 4\necho 5".to_string(),
        }]
    );
}

#[test]
fn external_editor_result_is_undoable_and_restores_original_atoms() {
    let mut state = test_state();
    state.composer.insert_str("draft ");
    state
        .composer
        .insert_str("line1\nline2\nline3\nline4\nline5");
    let original_atoms = state.composer.atoms().to_vec();

    let _ = state.apply_external_editor_result(Ok("from external editor".to_string()));
    assert_eq!(state.composer.expanded_text(), "from external editor");
    assert!(state.composer.undo());
    assert_eq!(state.composer.atoms(), original_atoms.as_slice());
    assert!(
        state
            .composer
            .atoms()
            .iter()
            .any(|atom| matches!(atom, Atom::Paste(_)))
    );
}
