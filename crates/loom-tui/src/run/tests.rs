use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::Duration;

use loom_app_client::{
    AppClient, ClientConfig, ClientError, EventStream, ExtensionUiAction, SessionInfo,
    SessionStatus, Snapshot, connect_stream,
};
use loom_protocol::{PromptContent, StreamingBehavior, parse_frame_bytes, read_frame, write_frame};
use serde_json::{Value, json};
use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::time::timeout;

use super::effects::{execute_effect, mime_for_path};
use super::{
    RunOptions, apply_run_options, copy_status_hint, drain_copy_requests, model_override_needed,
};
use crate::app::{AppState, Effect, RpcEffect, RpcOutcome, SessionTarget};
use crate::frame::FrameCoalescer;
use crate::input::{KeyStroke, TermInput};
use crate::keymap::{KeyMap, default_keymap};
use crate::keymap_config::KeymapSettings;
use crate::mouse::{MouseMode, MouseSettings};
use crate::notify::{
    NotificationCondition, NotificationMethodSetting, NotificationMode, NotificationPassthrough,
    NotificationSettings,
};
use crate::term::{
    Capability, CapabilityProfile, ControlOutcome, EmittedControl, MAX_CLIPBOARD_BYTES,
    RejectReason, TerminalMode, TerminalOutput,
};
use crate::theme::ThemeMode;

#[test]
fn connection_identity_resolves_workspace_and_label_from_initialize() {
    use loom_app_client::{InitializeResult, ServerCapabilities, ServerInfo, WorkspaceInfo};

    let initialized = InitializeResult {
        server_info: ServerInfo {
            name: "loom-app-server".to_string(),
            version: "0.1.0".to_string(),
        },
        protocol_version: loom_app_client::PROTOCOL_VERSION,
        api_version: 0,
        capabilities: ServerCapabilities::default(),
        workspace: Some(WorkspaceInfo {
            root: "/remote/project".to_string(),
            name: Some("project".to_string()),
        }),
    };

    assert_eq!(
        super::resolve_connection_identity("remote-1", "ssh host".to_string(), None, &initialized,),
        ("ssh host".to_string(), Some("/remote/project".to_string()))
    );
    assert_eq!(
        super::resolve_connection_identity("remote-1", String::new(), None, &initialized,),
        ("project".to_string(), Some("/remote/project".to_string()))
    );
    assert_eq!(
        super::resolve_connection_identity(
            "local-1",
            "local".to_string(),
            Some("/local".to_string()),
            &initialized,
        ),
        ("local".to_string(), Some("/local".to_string()))
    );

    let root_only = InitializeResult {
        workspace: Some(WorkspaceInfo {
            root: "/remote/root".to_string(),
            name: None,
        }),
        ..initialized
    };
    assert_eq!(
        super::resolve_connection_identity("remote-1", String::new(), None, &root_only,),
        ("/remote/root".to_string(), Some("/remote/root".to_string()))
    );

    let no_workspace = InitializeResult {
        workspace: None,
        ..root_only
    };
    assert_eq!(
        super::resolve_connection_identity("remote-2", String::new(), None, &no_workspace,),
        ("remote-2".to_string(), None)
    );
    assert_eq!(
        super::resolve_connection_identity("remote-2", "fallback".to_string(), None, &no_workspace,),
        ("fallback".to_string(), None)
    );
}

#[test]
fn model_override_is_needed_only_when_snapshot_model_differs() {
    assert!(!model_override_needed(
        Some("claude-sonnet"),
        "claude-sonnet"
    ));
    assert!(model_override_needed(Some("claude-sonnet"), "claude-opus"));
    assert!(model_override_needed(None, "claude-sonnet"));
    assert!(model_override_needed(Some(""), "claude-sonnet"));
}

#[test]
fn run_options_defaults_and_builders() {
    let options = RunOptions::new(SessionTarget::New { model: None }).with_workspace("/work");
    assert_eq!(options.workspace.as_deref(), Some("/work"));
    assert_eq!(options.theme_mode, ThemeMode::Auto);
    assert_eq!(options.model_override, None);
    assert_eq!(options.terminal_mode, None);
    assert_eq!(options.notifications, NotificationSettings::default());
    assert_eq!(options.keymap, default_keymap());
    assert_eq!(options.vim, crate::vim::VimSettings::default());
    assert_eq!(options.mouse, MouseSettings::default());

    let mouse = MouseSettings::default()
        .with_mode(MouseMode::On)
        .with_copy_on_select(true);

    let notifications = NotificationSettings {
        mode: NotificationMode::Auto,
        condition: NotificationCondition::Always,
        method: NotificationMethodSetting::Osc777,
        passthrough: NotificationPassthrough::Off,
        title_prefix: None,
    };
    let mut keymap = KeyMap::default_keymap();
    keymap
        .bind(
            crate::keymap::Context::Global,
            KeyStroke::ctrl('k'),
            crate::action::Action::ToggleTools,
        )
        .expect("bind");
    let vim = crate::vim::VimSettings::enabled(true).with_escape_sequence(Some("jj".to_string()));
    let options = options
        .with_theme_mode(ThemeMode::Light)
        .with_model_override("claude-opus")
        .with_terminal_mode(TerminalMode::Inline)
        .with_notifications(notifications.clone())
        .with_keymap(keymap.clone())
        .with_vim(vim.clone())
        .with_mouse(mouse);
    assert_eq!(options.theme_mode, ThemeMode::Light);
    assert_eq!(options.model_override.as_deref(), Some("claude-opus"));
    assert_eq!(options.terminal_mode, Some(TerminalMode::Inline));
    assert_eq!(options.notifications, notifications);
    assert_eq!(options.keymap, keymap);
    assert_eq!(options.vim, vim);
    assert_eq!(options.mouse, mouse);
}

#[test]
fn apply_run_options_applies_mouse_settings() {
    let mouse = MouseSettings::default()
        .with_mode(MouseMode::Off)
        .with_copy_on_select(true);
    let options = RunOptions::new(SessionTarget::New { model: None })
        .with_workspace("/work")
        .with_mouse(mouse);
    let mut state = AppState::from_snapshot(&minimal_snapshot()).with_workspace("/work");
    apply_run_options(&mut state, &options);
    assert_eq!(state.mouse_settings, mouse);
}

fn minimal_snapshot() -> Snapshot {
    Snapshot {
        session_id: "session-1".to_string(),
        log_epoch: 0,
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
    }
}

#[test]
fn run_options_keymap_applies_before_event_loop_dispatch() {
    let settings: KeymapSettings = serde_json::from_value(json!({
        "global": {"toggle_tools": "ctrl+k"},
        "composer": {"submit": "ctrl+s"},
    }))
    .expect("settings");
    let keymap = settings.resolve().expect("resolves");
    let options = RunOptions::new(SessionTarget::New { model: None })
        .with_workspace("/work")
        .with_keymap(keymap);
    let mut state = AppState::from_snapshot(&minimal_snapshot()).with_workspace("/work");
    apply_run_options(&mut state, &options);

    assert!(
        state
            .handle_term(TermInput::Key(KeyStroke::ctrl('o')))
            .is_empty()
    );
    assert!(!state.options.tools_expanded);
    assert!(
        state
            .handle_term(TermInput::Key(KeyStroke::ctrl('k')))
            .is_empty()
    );
    assert!(state.options.tools_expanded);

    state.composer.set_text("hello");
    assert!(
        state
            .handle_term(TermInput::Key(KeyStroke::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE
            )))
            .is_empty()
    );
    assert_eq!(state.composer.expanded_text(), "hello");
    let effects = state.handle_term(TermInput::Key(KeyStroke::ctrl('s')));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text { text: "hello".to_string() }]
    ));
}

#[test]
fn run_options_vim_applies_before_event_loop_dispatch() {
    let vim = crate::vim::VimSettings::enabled(true).with_escape_sequence(Some("jj".to_string()));
    let options = RunOptions::new(SessionTarget::New { model: None })
        .with_workspace("/work")
        .with_vim(vim.clone());
    let mut state = AppState::from_snapshot(&minimal_snapshot()).with_workspace("/work");
    apply_run_options(&mut state, &options);
    assert!(state.vim.enabled());
    assert_eq!(state.vim.mode(), crate::vim::VimMode::Normal);
    assert_eq!(state.vim.settings(), &vim);

    let _ = state.handle_term(TermInput::Key(KeyStroke::char('i')));
    let _ = state.handle_term(TermInput::Key(KeyStroke::char('a')));
    assert_eq!(state.vim.mode(), crate::vim::VimMode::Insert);
    assert_eq!(state.composer.expanded_text(), "a");
    let _ = state.handle_term(TermInput::Key(KeyStroke::char('j')));
    let _ = state.handle_term(TermInput::Key(KeyStroke::char('j')));
    assert_eq!(state.vim.mode(), crate::vim::VimMode::Normal);
    assert_eq!(state.composer.expanded_text(), "a");
    let effects = state.handle_term(TermInput::Key(KeyStroke::new(
        crossterm::event::KeyCode::Enter,
        crossterm::event::KeyModifiers::NONE,
    )));
    assert!(matches!(effects.as_slice(), [Effect::Prompt { .. }]));
}

#[test]
fn welcome_builder_refreshes_welcome_on_snapshot_and_state_changes() {
    use crate::run::WelcomeBuilder;
    use crate::welcome::WelcomeSpec;

    let builder = WelcomeBuilder::new(|info| {
        WelcomeSpec::new(info.model.clone().unwrap_or_else(|| "none".to_string()))
            .with_tagline(info.provider.clone().unwrap_or_else(|| "unset".to_string()))
    });
    let options = RunOptions::new(SessionTarget::New { model: None }).with_welcome_builder(builder);
    let mut state = AppState::from_snapshot(&minimal_snapshot());
    apply_run_options(&mut state, &options);
    assert_eq!(
        state.welcome.as_ref().map(|w| w.title.as_str()),
        Some("none")
    );

    // StateChanged event refreshes welcome immediately.
    let mut next_info = state.info.clone();
    next_info.model = Some("gpt-4.1".to_string());
    next_info.provider = Some("openai".to_string());
    let _ = state.handle_session_event(&loom_app_client::SessionEventParams {
        session_id: state.session_id.clone(),
        log_epoch: 0,
        seq: 1,
        event_id: "evt-1".to_string(),
        timestamp: 1_700_000_000_001,
        execution: None,
        frame: None,
        event: loom_app_client::SessionEvent::StateChanged { info: next_info },
    });
    assert_eq!(
        state.welcome.as_ref().map(|w| w.title.as_str()),
        Some("gpt-4.1")
    );
    assert_eq!(
        state.welcome.as_ref().and_then(|w| w.tagline.as_deref()),
        Some("openai")
    );

    // RpcOutcome::Refreshed refreshes welcome from the refreshed snapshot.
    let mut refreshed = minimal_snapshot();
    refreshed.session_id = state.session_id.clone();
    refreshed.seq = 2;
    refreshed.info.model = Some("claude-sonnet-4-5".to_string());
    refreshed.info.provider = Some("anthropic".to_string());
    let _ = state.apply_rpc(RpcOutcome::Refreshed {
        session_id: state.session_id.clone(),
        result: Ok(loom_app_client::SessionLoadResult {
            snapshot: refreshed,
        }),
    });
    assert_eq!(
        state.welcome.as_ref().map(|w| w.title.as_str()),
        Some("claude-sonnet-4-5")
    );
    assert_eq!(
        state.welcome.as_ref().and_then(|w| w.tagline.as_deref()),
        Some("anthropic")
    );
}

#[test]
fn mime_for_path_maps_known_extensions_case_insensitively() {
    assert_eq!(mime_for_path(Path::new("a.png")), "image/png");
    assert_eq!(mime_for_path(Path::new("a.jpg")), "image/jpeg");
    assert_eq!(mime_for_path(Path::new("a.JPEG")), "image/jpeg");
    assert_eq!(mime_for_path(Path::new("a.gif")), "image/gif");
    assert_eq!(mime_for_path(Path::new("a.webp")), "image/webp");
    assert_eq!(mime_for_path(Path::new("a.pdf")), "application/pdf");
    assert_eq!(mime_for_path(Path::new("a.txt")), "text/plain");
    assert_eq!(mime_for_path(Path::new("a.MD")), "text/markdown");
    assert_eq!(mime_for_path(Path::new("a.json")), "application/json");
    assert_eq!(
        mime_for_path(Path::new("a.unknown")),
        "application/octet-stream"
    );
    assert_eq!(
        mime_for_path(Path::new("README")),
        "application/octet-stream"
    );
    assert_eq!(
        mime_for_path(Path::new("dir.with.dot/file")),
        "application/octet-stream"
    );
}

#[test]
fn mime_for_path_maps_audio_and_video_extensions() {
    assert_eq!(mime_for_path(Path::new("clip.mp3")), "audio/mpeg");
    assert_eq!(mime_for_path(Path::new("clip.WAV")), "audio/wav");
    assert_eq!(mime_for_path(Path::new("clip.ogg")), "audio/ogg");
    assert_eq!(mime_for_path(Path::new("clip.m4a")), "audio/mp4");
    assert_eq!(mime_for_path(Path::new("clip.flac")), "audio/flac");
    assert_eq!(mime_for_path(Path::new("clip.aac")), "audio/aac");
    assert_eq!(mime_for_path(Path::new("clip.opus")), "audio/opus");
    assert_eq!(mime_for_path(Path::new("movie.mp4")), "video/mp4");
    assert_eq!(mime_for_path(Path::new("movie.WEBM")), "video/webm");
    assert_eq!(mime_for_path(Path::new("movie.mov")), "video/quicktime");
    assert_eq!(mime_for_path(Path::new("movie.mkv")), "video/x-matroska");
    assert_eq!(mime_for_path(Path::new("movie.avi")), "video/x-msvideo");
}

#[tokio::test]
async fn attach_file_rejects_oversized_sparse_file_via_metadata_without_reading() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("huge.bin");
    let file = std::fs::File::create(&path).expect("create sparse file");
    file.set_len(loom_app_client::MAX_ATTACHMENT_BYTES as u64 + 1)
        .expect("set_len");

    let (client_io, _peer_io) = tokio::io::duplex(64 * 1024);
    let (client, _events) = connect_stream(client_io, ClientConfig::new("test", "0.0.0"))
        .await
        .expect("connect");

    let outcome = execute_effect(RpcEffect::AttachFile { path }, &client, "session-1").await;
    match outcome {
        RpcOutcome::Attachment { name, result, .. } => {
            assert_eq!(name, "huge.bin");
            match result {
                Err(ClientError::Transport(message)) => {
                    assert!(
                        message.contains("exceeds maximum size"),
                        "expected oversized metadata error, got: {message}"
                    );
                }
                other => panic!("expected transport error from metadata check, got {other:?}"),
            }
        }
        other => panic!("expected attachment outcome, got {other:?}"),
    }
}

#[tokio::test]
async fn attach_file_resolves_relative_path_against_workspace() {
    use super::effects::{execute_effect_with_workspace, resolve_attachment_path};

    let dir = tempfile::tempdir().expect("tempdir");
    let notes_dir = dir.path().join("notes");
    std::fs::create_dir_all(&notes_dir).expect("mkdir");
    let file_path = notes_dir.join("clip.mp3");
    std::fs::write(&file_path, b"audio-bytes").expect("write");

    assert_eq!(
        resolve_attachment_path(Path::new("notes/clip.mp3"), Some(dir.path())),
        file_path
    );
    assert_eq!(
        resolve_attachment_path(&file_path, Some(Path::new("/other"))),
        file_path
    );
    assert_eq!(
        resolve_attachment_path(Path::new("notes/clip.mp3"), None),
        Path::new("notes/clip.mp3")
    );

    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        let workspace = dir.path().to_path_buf();
        async move {
            execute_effect_with_workspace(
                RpcEffect::AttachFile {
                    path: Path::new("notes/clip.mp3").to_path_buf(),
                },
                &client,
                "session-1",
                Some(&workspace),
            )
            .await
        }
    });

    let begin = peer.read_line().await.expect("attachment/begin");
    assert_eq!(begin["method"], "attachment/begin");
    assert_eq!(begin["params"]["name"], "clip.mp3");
    assert_eq!(begin["params"]["mime"], "audio/mpeg");
    assert_eq!(begin["params"]["total_bytes"], 11);
    let upload_id = begin["params"]["upload_id"].as_str().unwrap().to_string();
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": begin["id"],
        "result": {
            "upload_id": upload_id,
            "state": "staging",
            "next_chunk_index": 0
        }
    }))
    .await;

    let chunk = peer.read_line().await.expect("attachment/chunk");
    assert_eq!(chunk["method"], "attachment/chunk");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": chunk["id"],
        "result": {
            "upload_id": upload_id,
            "next_chunk_index": 1
        }
    }))
    .await;

    let commit = peer.read_line().await.expect("attachment/commit");
    assert_eq!(commit["method"], "attachment/commit");
    let sha = commit["params"]["sha256"]
        .as_str()
        .unwrap_or("0000000000000000000000000000000000000000000000000000000000000000")
        .to_string();
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": commit["id"],
        "result": {
            "ref": {
                "ref": {
                    "id": "blob-1",
                    "location": "blobs/blob-1",
                    "bytes": 11
                },
                "bytes": 11,
                "name": "clip.mp3",
                "media_type": "audio/mpeg",
                "sha256": sha,
                "kind": "audio"
            }
        }
    }))
    .await;

    let outcome = timeout(Duration::from_secs(5), task)
        .await
        .expect("timeout")
        .expect("join");
    match outcome {
        RpcOutcome::Attachment {
            name,
            result: Ok(committed),
            ..
        } => {
            assert_eq!(name, "clip.mp3");
            assert_eq!(committed.attachment_ref.media_type, "audio/mpeg");
        }
        other => panic!("expected committed attachment, got {other:?}"),
    }
}

#[tokio::test]
async fn attach_file_rejects_directory_without_server_call() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (client_io, _peer_io) = tokio::io::duplex(64 * 1024);
    let (client, _events) = connect_stream(client_io, ClientConfig::new("test", "0.0.0"))
        .await
        .expect("connect");

    let outcome = execute_effect(
        RpcEffect::AttachFile {
            path: dir.path().to_path_buf(),
        },
        &client,
        "session-1",
    )
    .await;
    match outcome {
        RpcOutcome::Attachment { result, .. } => match result {
            Err(ClientError::Transport(message)) => {
                assert!(
                    message.contains("not a regular file"),
                    "expected directory rejection message, got: {message}"
                );
            }
            other => panic!("expected transport error, got {other:?}"),
        },
        other => panic!("expected attachment outcome, got {other:?}"),
    }
}

#[tokio::test]
async fn attach_file_read_failure_reports_transport_error_without_server_call() {
    let (client_io, _peer_io) = tokio::io::duplex(64 * 1024);
    let (client, _events) = connect_stream(client_io, ClientConfig::new("test", "0.0.0"))
        .await
        .expect("connect");
    let missing = std::env::temp_dir().join(format!(
        "loom-tui-missing-{}-attachment.txt",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&missing);

    let outcome = execute_effect(
        RpcEffect::AttachFile {
            path: missing.clone(),
        },
        &client,
        "session-1",
    )
    .await;
    match outcome {
        RpcOutcome::Attachment { name, result, .. } => {
            assert_eq!(
                name,
                missing
                    .file_name()
                    .expect("file name")
                    .to_string_lossy()
                    .into_owned()
            );
            match result {
                Err(ClientError::Transport(message)) => {
                    assert!(message.starts_with("read "), "{message}");
                    assert!(
                        message.contains(&missing.display().to_string()),
                        "{message}"
                    );
                }
                other => panic!("expected transport error, got {other:?}"),
            }
        }
        other => panic!("expected attachment outcome, got {other:?}"),
    }
}

pub(in crate::run) struct Peer {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

impl Peer {
    fn new(stream: DuplexStream) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(reader),
            writer,
        }
    }

    pub(in crate::run) async fn read_line(&mut self) -> Option<Value> {
        let frame = read_frame(&mut self.reader, 4 * 1024 * 1024)
            .await
            .expect("frame read")?;
        let line = parse_frame_bytes(&frame).expect("utf8 frame");
        Some(serde_json::from_str(line).expect("json frame"))
    }

    pub(in crate::run) async fn send(&mut self, value: &Value) {
        let line = serde_json::to_string(value).expect("serialize frame");
        write_frame(&mut self.writer, &line)
            .await
            .expect("write frame");
    }
}

pub(in crate::run) async fn connect_pair() -> (AppClient, EventStream, Peer) {
    let (client_io, peer_io) = tokio::io::duplex(1024 * 1024);
    let (client, events) = connect_stream(client_io, ClientConfig::new("test-client", "0.4.0"))
        .await
        .expect("connect");
    (client, events, Peer::new(peer_io))
}

#[tokio::test]
async fn load_tree_effect_calls_session_tree() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move { execute_effect(RpcEffect::LoadTree, &client, "s1").await }
    });
    let request = peer.read_line().await.expect("session/tree request");
    assert_eq!(request["method"], "session/tree");
    assert_eq!(request["params"], json!({"session_id": "s1"}));
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "session_id": "s1",
            "leaf": "a1",
            "active_path": ["u1", "a1"],
            "nodes": [
                {
                    "id": "u1",
                    "kind": "message",
                    "role": "user",
                    "label": "hello",
                    "on_path": true
                },
                {
                    "id": "a1",
                    "parent_id": "u1",
                    "kind": "message",
                    "role": "assistant",
                    "label": "hi",
                    "on_path": true
                }
            ]
        }
    }))
    .await;
    let outcome = timeout(Duration::from_secs(5), task)
        .await
        .expect("timeout")
        .expect("join");
    match outcome {
        RpcOutcome::Tree {
            session_id,
            result: Ok(tree),
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(tree.session_id, "s1");
            assert_eq!(tree.leaf.as_deref(), Some("a1"));
            assert_eq!(tree.active_path, ["u1".to_string(), "a1".to_string()]);
            assert_eq!(tree.nodes.len(), 2);
            assert_eq!(tree.nodes[1].parent_id.as_deref(), Some("u1"));
            assert!(tree.nodes[0].on_path);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[tokio::test]
async fn switch_leaf_effect_passes_summary_flag_and_decodes_result() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move {
            execute_effect(
                RpcEffect::SwitchLeaf {
                    entry_id: "u2".to_string(),
                    summarize: true,
                },
                &client,
                "s1",
            )
            .await
        }
    });
    let request = peer.read_line().await.expect("session/switch_leaf request");
    assert_eq!(request["method"], "session/switch_leaf");
    assert_eq!(
        request["params"],
        json!({"session_id": "s1", "entry_id": "u2", "summarize": true})
    );
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "session_id": "s1",
            "leaf": "u2",
            "summary": "branch summary"
        }
    }))
    .await;
    let outcome = timeout(Duration::from_secs(5), task)
        .await
        .expect("timeout")
        .expect("join");
    match outcome {
        RpcOutcome::SwitchLeaf {
            session_id,
            result: Ok(switched),
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(switched.session_id, "s1");
            assert_eq!(switched.leaf.as_deref(), Some("u2"));
            assert_eq!(switched.summary.as_deref(), Some("branch summary"));
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[tokio::test]
async fn file_search_and_cancel_spawn_concurrently() {
    let (client, _events, mut peer) = connect_pair().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    super::spawn_file_search_effect(
        Effect::FileSearch {
            search_id: "s1".to_string(),
            query: "ma".to_string(),
        },
        &client,
        &tx,
        &mut tasks,
    );
    super::spawn_file_search_effect(
        Effect::FileSearchCancel {
            search_id: "s1".to_string(),
        },
        &client,
        &tx,
        &mut tasks,
    );

    // Both requests must reach the peer before either response is written; a
    // cancel queued behind the search on a serial effect lane would stay unsent.
    let mut seen = std::collections::HashMap::new();
    for _ in 0..2 {
        let request = timeout(Duration::from_secs(5), peer.read_line())
            .await
            .expect("request timeout")
            .expect("request frame");
        let method = request["method"].as_str().expect("method").to_string();
        seen.insert(method, request);
    }
    let search = seen.remove("files/search").expect("files/search request");
    let cancel = seen
        .remove("files/search/cancel")
        .expect("files/search/cancel request");
    assert_eq!(search["params"]["search_id"], "s1");
    assert_eq!(search["params"]["query"], "ma");
    assert_eq!(cancel["params"]["search_id"], "s1");

    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": cancel["id"],
        "result": {"search_id": "s1", "cancelled": true}
    }))
    .await;
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": search["id"],
        "result": {
            "search_id": "s1",
            "query": "ma",
            "matches": [],
            "truncated": false
        }
    }))
    .await;

    let mut got_search = false;
    let mut got_cancel = false;
    for _ in 0..2 {
        let outcome = timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("outcome timeout")
            .expect("outcome");
        match outcome {
            RpcOutcome::FileSearch {
                search_id,
                query,
                result,
            } => {
                assert_eq!(search_id, "s1");
                assert_eq!(query, "ma");
                assert!(matches!(result, Ok(found) if found.matches.is_empty()));
                got_search = true;
            }
            RpcOutcome::FileSearchCancelled { search_id, result } => {
                assert_eq!(search_id, "s1");
                assert!(matches!(result, Ok(ack) if ack.cancelled));
                got_cancel = true;
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    assert!(got_search && got_cancel);
    while let Some(joined) = timeout(Duration::from_secs(5), tasks.join_next())
        .await
        .expect("task join timeout")
    {
        joined.expect("search task panicked");
    }
}

#[tokio::test]
async fn extension_ui_resolve_effect_uses_explicit_session_id_and_values() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move {
            execute_effect(
                RpcEffect::ExtensionUiResolve {
                    session_id: "session-old".to_string(),
                    request_id: "req-1".to_string(),
                    action: ExtensionUiAction::Submitted,
                    action_id: None,
                    values: BTreeMap::from([
                        ("color".to_string(), json!("blue")),
                        ("verbose".to_string(), json!(true)),
                    ]),
                },
                &client,
                "session-current",
            )
            .await
        }
    });
    let request = peer
        .read_line()
        .await
        .expect("extension/ui/resolve request");
    assert_eq!(request["method"], "extension/ui/resolve");
    assert_eq!(
        request["params"],
        json!({
            "session_id": "session-old",
            "request_id": "req-1",
            "action": "submitted",
            "values": {"color": "blue", "verbose": true}
        })
    );
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"request_id": "req-1", "resolved": true}
    }))
    .await;
    let outcome = timeout(Duration::from_secs(5), task)
        .await
        .expect("timeout")
        .expect("join");
    match outcome {
        RpcOutcome::ExtensionUiResolved {
            session_id,
            request_id,
            result: Ok(resolved),
        } => {
            assert_eq!(session_id, "session-old");
            assert_eq!(request_id, "req-1");
            assert_eq!(resolved.request_id, "req-1");
            assert!(resolved.resolved);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[tokio::test]
async fn load_history_effect_calls_session_history_with_cursor() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move {
            execute_effect(
                RpcEffect::LoadHistory {
                    before_entry_id: Some("e2".to_string()),
                },
                &client,
                "s1",
            )
            .await
        }
    });
    let request = peer.read_line().await.expect("session/history request");
    assert_eq!(request["method"], "session/history");
    assert_eq!(
        request["params"],
        json!({"session_id": "s1", "before_entry_id": "e2"})
    );
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "session_id": "s1",
            "messages": [],
            "next_cursor": "e1"
        }
    }))
    .await;
    let outcome = timeout(Duration::from_secs(5), task)
        .await
        .expect("timeout")
        .expect("join");
    match outcome {
        RpcOutcome::History {
            session_id,
            before_entry_id,
            result: Ok(page),
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(before_entry_id.as_deref(), Some("e2"));
            assert_eq!(page.session_id, "s1");
            assert!(page.messages.is_empty());
            assert_eq!(page.next_cursor.as_deref(), Some("e1"));
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[test]
fn copy_status_hint_maps_control_outcomes() {
    assert_eq!(
        copy_status_hint(ControlOutcome::Emitted(EmittedControl::ClipboardOsc52)),
        "copied to clipboard"
    );
    assert_eq!(
        copy_status_hint(ControlOutcome::Unsupported(Capability::ClipboardOsc52)),
        "clipboard copy is not supported by this terminal"
    );
    assert_eq!(
        copy_status_hint(ControlOutcome::Rejected(RejectReason::TooLarge {
            limit: MAX_CLIPBOARD_BYTES,
            size: MAX_CLIPBOARD_BYTES + 1,
        })),
        "selection is too large to copy"
    );
    assert_eq!(
        copy_status_hint(ControlOutcome::Rejected(RejectReason::Empty)),
        "nothing to copy"
    );
    assert_eq!(
        copy_status_hint(ControlOutcome::Rejected(RejectReason::InsideFrame)),
        "clipboard copy failed"
    );
    assert_eq!(
        copy_status_hint(ControlOutcome::Rejected(RejectReason::Inactive)),
        "clipboard copy failed"
    );
}

#[test]
fn drain_copy_requests_emits_between_frames_sets_hint_and_drains_queue() {
    let mut state = AppState::from_snapshot(&minimal_snapshot()).with_workspace("/work");
    let initial_cells = state.transcript.cells().len();
    let mut requests: VecDeque<String> = ["first", "second", "third"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut coalescer = FrameCoalescer::new(Duration::from_millis(100));
    let now = Duration::from_millis(40);
    let outcomes = [
        ControlOutcome::Emitted(EmittedControl::ClipboardOsc52),
        ControlOutcome::Unsupported(Capability::ClipboardOsc52),
        ControlOutcome::Rejected(RejectReason::TooLarge {
            limit: MAX_CLIPBOARD_BYTES,
            size: MAX_CLIPBOARD_BYTES + 1,
        }),
    ];
    let mut iter = outcomes.into_iter();
    let mut copied = Vec::new();
    drain_copy_requests(&mut state, &mut requests, &mut coalescer, now, |text| {
        copied.push(text.to_string());
        Ok(iter.next().expect("scripted outcome"))
    })
    .expect("drain");

    assert_eq!(copied, ["first", "second", "third"]);
    assert!(requests.is_empty());
    assert_eq!(
        state.status_hint.as_deref(),
        Some("selection is too large to copy")
    );
    assert!(coalescer.is_pending());
    assert_eq!(coalescer.next_deadline(), Some(now));
    assert_eq!(state.transcript.cells().len(), initial_cells);
}

#[test]
fn drain_copy_requests_uses_serialized_output_arbiter_for_osc52() {
    let profile = CapabilityProfile {
        is_tty: true,
        clipboard_osc52: true,
        ..CapabilityProfile::default()
    };
    let mut output = TerminalOutput::new(Vec::new(), profile);
    let mut state = AppState::from_snapshot(&minimal_snapshot()).with_workspace("/work");
    let mut requests = VecDeque::from(["hello".to_string()]);
    let mut coalescer = FrameCoalescer::new(Duration::from_millis(100));

    drain_copy_requests(
        &mut state,
        &mut requests,
        &mut coalescer,
        Duration::from_millis(10),
        |text| Ok(output.copy_to_clipboard(text).expect("copy write")),
    )
    .expect("drain");

    assert_eq!(state.status_hint.as_deref(), Some("copied to clipboard"));
    assert_eq!(output.into_inner(), b"\x1b]52;c;aGVsbG8=\x07".to_vec());
}
