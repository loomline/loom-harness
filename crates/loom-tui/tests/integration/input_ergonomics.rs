use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    AttachmentCommitResult, AttachmentRef, SessionInfo, SessionStatus, Snapshot,
};
use loom_tui::app::{AppState, AttachmentChip, Effect, RpcOutcome};
use loom_tui::clipboard::{ClipboardImage, ClipboardProvider};
use loom_tui::input::{KeyStroke, TermInput};
use loom_tui::input_prefix::InputPrefixSpec;
use loom_tui::run::RunOptions;
use loom_tui::{PromptHistoryStore, SessionTarget, Theme, compose};
use ratatui::layout::Rect;

fn empty_state() -> AppState {
    AppState::from_snapshot(&Snapshot {
        session_id: "s-ergonomics".to_string(),
        log_epoch: 1,
        seq: 0,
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
    })
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> TermInput {
    TermInput::Key(KeyStroke::new(code, modifiers))
}

fn plain(ch: char) -> TermInput {
    key(KeyCode::Char(ch), KeyModifiers::NONE)
}

fn ctrl(ch: char) -> TermInput {
    key(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn scene_text(lines: &[ratatui::text::Line<'static>]) -> String {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Default)]
struct MemoryHistoryStore {
    entries: Mutex<Vec<String>>,
}

impl MemoryHistoryStore {
    fn seeded(items: &[&str]) -> Self {
        Self {
            entries: Mutex::new(items.iter().map(|s| (*s).to_string()).collect()),
        }
    }
}

impl PromptHistoryStore for MemoryHistoryStore {
    fn load(&self) -> Vec<loom_tui::HistoryEntry> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .map(|s| loom_tui::HistoryEntry::from_plain_text(s))
            .collect()
    }

    fn append(&self, entry: &loom_tui::HistoryEntry) {
        self.entries.lock().unwrap().push(entry.plain_text());
    }
}

struct StubClipboard {
    image: Option<ClipboardImage>,
}

impl ClipboardProvider for StubClipboard {
    fn read_image(&self) -> Result<Option<ClipboardImage>, String> {
        Ok(self.image.clone())
    }
}

fn chip(name: &str) -> AttachmentChip {
    AttachmentChip {
        attachment: AttachmentRef {
            artifact_ref: loom_app_client::ArtifactRef {
                id: format!("att-{name}"),
                location: format!("blobs/att-{name}"),
                bytes: 4,
                sha256: None,
            },
            name: name.to_string(),
            media_type: "image/png".to_string(),
            bytes: 4,
            sha256: "00".repeat(32),
            kind: loom_app_client::MediaKind::Image,
        },
        name: name.to_string(),
    }
}

#[test]
fn history_search_filters_cycles_accepts_and_restores_draft_on_escape() {
    let mut state = empty_state();
    state.composer.push_history("first alpha build");
    state.composer.push_history("unrelated prompt");
    state.composer.push_history("Second ALPHA test");
    state.composer.set_text("unsent draft");

    state.handle_term(ctrl('r'));
    assert!(state.history_search.is_active());
    assert_eq!(state.history_search.selected_position(), Some((1, 3)));

    for ch in "alpha".chars() {
        state.handle_term(plain(ch));
    }
    assert_eq!(state.history_search.selected_position(), Some((1, 2)));
    assert_eq!(
        state
            .history_search
            .selected_entry(state.composer.history())
            .map(loom_tui::HistoryEntry::plain_text),
        Some("Second ALPHA test".to_string())
    );

    let theme = Theme::dark();
    let scene = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    let footer_y = scene.footer.as_ref().unwrap().area.y;
    let footer = scene_text(&scene.footer.unwrap().lines);
    assert!(footer.contains("1/2"), "footer was: {footer}");
    assert_eq!(
        scene.cursor.map(|cursor| cursor.y),
        Some(footer_y),
        "Ctrl+R history search cursor must sit on the footer row"
    );

    // Ctrl+R / Up cycles older, Down cycles newer.
    state.handle_term(ctrl('r'));
    assert_eq!(state.history_search.selected_position(), Some((2, 2)));
    assert_eq!(
        state
            .history_search
            .selected_entry(state.composer.history())
            .map(loom_tui::HistoryEntry::plain_text),
        Some("first alpha build".to_string())
    );
    state.handle_term(key(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(state.history_search.selected_position(), Some((1, 2)));
    state.handle_term(key(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(state.history_search.selected_position(), Some((2, 2)));

    // Esc cancels and restores the original draft.
    state.handle_term(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!state.history_search.is_active());
    assert_eq!(state.composer.expanded_text(), "unsent draft");

    // Re-open, type a non-matching query, verify "no match" appears, then accept match.
    state.handle_term(ctrl('r'));
    for ch in "zzzz".chars() {
        state.handle_term(plain(ch));
    }
    assert_eq!(state.history_search.selected_position(), None);
    let scene = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    let footer = scene_text(&scene.footer.unwrap().lines);
    assert!(footer.contains("no match"), "footer was: {footer}");

    // Backspace back to empty, cycle to older match, and accept with Enter.
    for _ in 0..4 {
        state.handle_term(key(KeyCode::Backspace, KeyModifiers::NONE));
    }
    state.handle_term(key(KeyCode::Up, KeyModifiers::NONE));
    state.handle_term(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!state.history_search.is_active());
    assert_eq!(state.composer.expanded_text(), "unrelated prompt");
}

#[test]
fn drag_and_drop_file_paste_emits_attach_file_while_multiline_inserts_text() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("diagram.png");
    std::fs::write(&file, b"\x89PNG\r\n\x1a\npng").expect("write");
    let path_str = file.to_string_lossy().into_owned();

    let mut state = empty_state();
    state.set_capabilities(loom_app_client::ServerCapabilities {
        attachments: true,
        media: vec![
            loom_app_client::MediaKind::Image,
            loom_app_client::MediaKind::File,
        ],
        ..loom_app_client::ServerCapabilities::default()
    });
    let effects = state.handle_term(TermInput::Paste(path_str.clone()));
    assert_eq!(effects, vec![Effect::AttachFile { path: file.clone() }]);
    assert!(state.composer.is_empty());

    let quoted = format!("'{path_str}'");
    let effects = state.handle_term(TermInput::Paste(quoted));
    assert_eq!(effects, vec![Effect::AttachFile { path: file.clone() }]);
    assert!(state.composer.is_empty());

    let double_quoted = format!("\"{path_str}\"");
    let effects = state.handle_term(TermInput::Paste(double_quoted));
    assert_eq!(effects, vec![Effect::AttachFile { path: file }]);
    assert!(state.composer.is_empty());

    let multiline = format!("{path_str}\nsecond line");
    let effects = state.handle_term(TermInput::Paste(multiline.clone()));
    assert!(effects.is_empty());
    assert_eq!(state.composer.expanded_text(), multiline);
}

#[test]
fn per_chip_attachment_removal_uses_backspace_when_empty_and_alt_backspace_always() {
    let mut state = empty_state();
    state.attachments.push(chip("first.png"));
    state.attachments.push(chip("second.png"));

    // Empty composer: plain Backspace pops last chip.
    state.handle_term(key(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(state.attachments.len(), 1);
    assert_eq!(state.attachments[0].name, "first.png");
    assert_eq!(
        state.status_hint.as_deref(),
        Some("removed attachment second.png")
    );

    // Non-empty composer: plain Backspace deletes text instead of chip.
    state.composer.set_text("hi");
    state.handle_term(key(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(state.composer.expanded_text(), "h");
    assert_eq!(state.attachments.len(), 1);

    // Non-empty composer: Alt+Backspace kills previous word without popping chip.
    state.handle_term(key(KeyCode::Backspace, KeyModifiers::ALT));
    assert_eq!(state.composer.expanded_text(), "");
    assert_eq!(state.attachments.len(), 1);

    // Empty composer: Alt+Backspace pops the remaining attachment chip.
    state.handle_term(key(KeyCode::Backspace, KeyModifiers::ALT));
    assert!(state.attachments.is_empty());
    assert_eq!(
        state.status_hint.as_deref(),
        Some("removed attachment first.png")
    );
}

#[test]
fn ctrl_v_emits_clipboard_image_effect_and_status_hint_avoids_error_notice() {
    let mut state = empty_state();
    state.set_capabilities(loom_app_client::ServerCapabilities {
        attachments: true,
        media: vec![
            loom_app_client::MediaKind::Image,
            loom_app_client::MediaKind::File,
        ],
        ..loom_app_client::ServerCapabilities::default()
    });
    let effects = state.handle_term(ctrl('v'));
    assert_eq!(effects, vec![Effect::PasteClipboardImage]);

    state.apply_rpc(RpcOutcome::StatusHint {
        session_id: "s-ergonomics".to_string(),
        hint: "no image in clipboard".to_string(),
    });
    assert_eq!(state.status_hint.as_deref(), Some("no image in clipboard"));
    assert!(state.transcript.cells().is_empty());

    let committed = AttachmentCommitResult {
        attachment_ref: chip("clipboard.png").attachment,
    };
    state.apply_rpc(RpcOutcome::Attachment {
        session_id: "s-ergonomics".to_string(),
        name: "clipboard.png".to_string(),
        result: Ok(committed),
    });
    assert_eq!(state.attachments.len(), 1);
    assert_eq!(state.attachments[0].name, "clipboard.png");
}

#[test]
fn run_options_supports_replacing_or_disabling_history_and_clipboard() {
    let store = Arc::new(MemoryHistoryStore::seeded(&["one", "two"]));
    let provider = Arc::new(StubClipboard { image: None });
    let options = RunOptions::new(SessionTarget::New { model: None })
        .with_history_store(store)
        .with_clipboard_provider(Some(provider))
        .with_input_prefix(InputPrefixSpec::new("!", "run", "command"));
    assert!(options.history_store.is_some());
    assert!(options.clipboard_provider.is_some());
    assert_eq!(options.input_prefixes.len(), 1);

    let disabled = options
        .without_history_store()
        .with_clipboard_provider(None);
    assert!(disabled.history_store.is_none());
    assert!(disabled.clipboard_provider.is_none());
}

#[test]
fn input_prefix_renders_accent_label_and_dispatches_longest_matching_command() {
    let mut state = empty_state();
    state.input_prefixes = vec![
        InputPrefixSpec::new("!", "ctx-cmd", "context"),
        InputPrefixSpec::new("!!", "local-cmd", "local"),
    ];
    let theme = Theme::dark();

    // Bare prefix with empty suffix does not label or dispatch as command.
    state.composer.set_text("!");
    let scene = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    let composer_text = scene_text(&scene.composer.unwrap().lines);
    assert!(
        !composer_text.contains("context"),
        "unexpected label: {composer_text}"
    );

    // Double prefix matches longest spec, tints border with accent, and shows label.
    state.composer.set_text("!!status");
    let scene = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    let composer_region = scene.composer.unwrap();
    let top_border = scene_text(&composer_region.lines[..1]);
    assert!(top_border.contains("local"), "top border was: {top_border}");
    assert_eq!(composer_region.lines[0].spans[0].style, theme.accent);

    let effects = state.handle_term(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::RunCommand {
            name: "local-cmd".to_string(),
            arguments: "status".to_string(),
        }]
    );
    assert!(state.composer.is_empty());

    // Single prefix routes to the shorter spec.
    state.composer.set_text("!echo hi");
    let effects = state.handle_term(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::RunCommand {
            name: "ctx-cmd".to_string(),
            arguments: "echo hi".to_string(),
        }]
    );

    // Non-accent prefix preserves border style while still showing label.
    state.input_prefixes = vec![InputPrefixSpec::new(":", "meta", "meta").with_accent(false)];
    state.composer.set_text(":info");
    let scene = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    let composer_region = scene.composer.unwrap();
    let top_border = scene_text(&composer_region.lines[..1]);
    assert!(top_border.contains("meta"), "top border was: {top_border}");
    assert_eq!(composer_region.lines[0].spans[0].style, theme.border);
}

#[test]
fn read_only_tab_blocks_input_prefix_dispatch() {
    let mut state = empty_state();
    state.read_only = true;
    state.input_prefixes = vec![
        InputPrefixSpec::new("!", "ctx-cmd", "context"),
        InputPrefixSpec::new("!!", "local-cmd", "local"),
    ];

    state.composer.set_text("!echo hi");
    let effects = state.handle_term(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.is_empty(), "read-only tab dispatched: {effects:?}");
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|hint| hint.contains("prompt submission disabled")),
        "status hint was: {:?}",
        state.status_hint
    );

    state.composer.set_text("!!status");
    let effects = state.handle_term(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.is_empty(), "read-only tab dispatched: {effects:?}");
}

#[test]
fn cancelling_history_search_preserves_editor_undo_stack() {
    let mut state = empty_state();
    state.composer.push_history("older prompt");
    state.composer.insert_str("draft");
    state.composer.insert_char('!');

    state.handle_term(ctrl('r'));
    assert!(state.history_search.is_active());
    state.handle_term(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!state.history_search.is_active());
    assert_eq!(state.composer.expanded_text(), "draft!");

    assert!(
        state.composer.undo(),
        "undo stack must survive Ctrl+R followed by Esc"
    );
    assert_eq!(state.composer.expanded_text(), "draft");
}
