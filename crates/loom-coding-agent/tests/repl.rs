use loom_testing::ScriptedProvider;
use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;
use std::sync::Arc;

use futures::stream;
use loom_coding_agent::config::Config;
use loom_coding_agent::headless::OutputFormat;
use loom_coding_agent::render::Renderer;
use loom_coding_agent::repl::{
    CliArgs, CommandAction, handle_command, is_command, parse_cli_args, run_repl_with_lines, usage,
};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, LoomError, Message, MessageDelta,
    ModelEvent, ModelProvider, ToolResult,
};
use loom_session::EntryKind;
use serde_json::json;

fn test_config() -> Config {
    Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    }
}

fn text_response(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
}

fn session_in(dir: &tempfile::TempDir, responses: Vec<Vec<ModelEvent>>) -> CodingSession {
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(responses));
    CodingSession::builder(dir.path())
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap()
}

fn parse(list: &[&str]) -> Result<CliArgs, String> {
    let args: Vec<String> = list.iter().map(|s| s.to_string()).collect();
    parse_cli_args(&args)
}

fn render_events(events: &[AgentEvent]) -> String {
    let mut renderer = Renderer::new(Vec::new());
    for event in events {
        renderer.render(event);
    }
    renderer.flush();
    String::from_utf8(renderer.into_inner()).unwrap()
}

// ---------------------------------------------------------------------------
// CLI argument parsing
// ---------------------------------------------------------------------------

#[test]
fn cli_args_empty() {
    assert_eq!(
        parse(&[]).unwrap(),
        CliArgs {
            resume: None,
            app_server: false,
            repl: false,
            workspaces: Vec::new(),
            connects: Vec::new(),
            help: false,
            version: false,
            print: None,
            output_format: OutputFormat::Text,
            model: None,
            permission_mode: None,
            ui_mode: None,
            session: None,
        }
    );
}

#[test]
fn cli_args_repl_flag_and_conflicts() {
    let repl_only = parse(&["--repl"]).unwrap();
    assert!(repl_only.repl);
    assert!(!repl_only.app_server);
    assert!(repl_only.print.is_none());

    // --repl composes with REPL-only options such as --resume and --workspace.
    let combined = parse(&["--repl", "--resume", "abc", "--workspace", "/tmp/ws"]).unwrap();
    assert!(combined.repl);
    assert_eq!(combined.resume.as_deref(), Some("abc"));
    assert_eq!(
        combined.workspaces,
        vec![std::path::PathBuf::from("/tmp/ws")]
    );

    let with_app_server = parse(&["--repl", "--app-server"]).unwrap_err();
    assert!(
        with_app_server.contains("--repl")
            && with_app_server.contains("--app-server")
            && with_app_server.contains("usage"),
        "unexpected error: {with_app_server}"
    );
    let with_print = parse(&["--repl", "--print", "hello"]).unwrap_err();
    assert!(
        with_print.contains("--repl")
            && with_print.contains("--print")
            && with_print.contains("usage"),
        "unexpected error: {with_print}"
    );
    assert!(usage().contains("--repl"));
}

#[test]
fn cli_args_resume_forms() {
    let separate = parse(&["--resume", "abc123"]).unwrap();
    assert_eq!(separate.resume.as_deref(), Some("abc123"));
    assert!(!separate.help);
    assert!(!separate.version);

    let equals = parse(&["--resume=abc123"]).unwrap();
    assert_eq!(equals.resume.as_deref(), Some("abc123"));
}

#[test]
fn cli_args_help_and_version() {
    for flag in ["-h", "--help"] {
        let parsed = parse(&[flag]).unwrap();
        assert!(parsed.help, "{flag} should set help");
        assert!(!parsed.version);
        assert!(parsed.resume.is_none());
    }
    for flag in ["-V", "--version"] {
        let parsed = parse(&[flag]).unwrap();
        assert!(parsed.version, "{flag} should set version");
        assert!(!parsed.help);
        assert!(parsed.resume.is_none());
    }
}

#[test]
fn cli_args_app_server_and_workspace_forms() {
    let flag = parse(&["--app-server"]).unwrap();
    assert!(flag.app_server);
    assert!(flag.workspaces.is_empty());
    assert!(flag.resume.is_none());

    let separate = parse(&["--app-server", "--workspace", "/tmp/ws"]).unwrap();
    assert!(separate.app_server);
    assert_eq!(
        separate.workspaces,
        vec![std::path::PathBuf::from("/tmp/ws")]
    );

    let equals = parse(&["--workspace=/tmp/other", "--app-server"]).unwrap();
    assert!(equals.app_server);
    assert_eq!(
        equals.workspaces,
        vec![std::path::PathBuf::from("/tmp/other")]
    );

    let repl = parse(&["--workspace", "/tmp/ws"]).unwrap();
    assert!(!repl.app_server);
    assert_eq!(repl.workspaces, vec![std::path::PathBuf::from("/tmp/ws")]);

    let conflict = parse(&["--resume", "abc", "--app-server"]).unwrap_err();
    assert!(
        conflict.contains("--resume")
            && conflict.contains("--app-server")
            && conflict.contains("usage"),
        "unexpected error: {conflict}"
    );
    let missing = parse(&["--app-server", "--workspace"]).unwrap_err();
    assert!(
        missing.contains("--workspace") && missing.contains("usage"),
        "unexpected error: {missing}"
    );
    let empty = parse(&["--workspace="]).unwrap_err();
    assert!(empty.contains("--workspace"), "{empty}");
}

#[test]
fn cli_args_workspaces_and_connects_preserve_order() {
    let parsed = parse(&[
        "--workspace",
        "/tmp/a",
        "--workspace=/tmp/b",
        "--connect",
        "ssh host-a loom --app-server",
        "--connect=ssh host-b loom --app-server",
    ])
    .unwrap();
    assert_eq!(
        parsed.workspaces,
        vec![
            std::path::PathBuf::from("/tmp/a"),
            std::path::PathBuf::from("/tmp/b"),
        ]
    );
    assert_eq!(
        parsed.connects,
        vec![
            "ssh host-a loom --app-server",
            "ssh host-b loom --app-server",
        ]
    );
}

#[test]
fn cli_args_connect_rejects_missing_or_invalid_values() {
    for args in [
        vec!["--connect"],
        vec!["--connect", ""],
        vec!["--connect", "-x"],
        vec!["--connect="],
    ] {
        let error = parse(&args).unwrap_err();
        assert!(
            error.contains("--connect") && error.contains("usage"),
            "unexpected error for {args:?}: {error}"
        );
    }
    let missing_workspace = parse(&["--workspace", "--connect", "cmd"]).unwrap_err();
    assert!(
        missing_workspace.contains("--workspace") && missing_workspace.contains("usage"),
        "unexpected error: {missing_workspace}"
    );
}

#[test]
fn cli_args_non_tui_rejects_multiple_workspaces_and_connects() {
    for args in [
        vec![
            "--print",
            "hi",
            "--workspace",
            "/tmp/a",
            "--workspace",
            "/tmp/b",
        ],
        vec!["--repl", "--workspace", "/tmp/a", "--workspace=/tmp/b"],
        vec![
            "--app-server",
            "--workspace",
            "/tmp/a",
            "--workspace",
            "/tmp/b",
        ],
    ] {
        let error = parse(&args).unwrap_err();
        assert!(
            error.contains("multiple --workspace") && error.contains("usage"),
            "unexpected error for {args:?}: {error}"
        );
    }
    for args in [
        vec!["--print", "hi", "--connect", "cmd"],
        vec!["--repl", "--connect=cmd"],
        vec!["--app-server", "--connect", "cmd"],
    ] {
        let error = parse(&args).unwrap_err();
        assert!(
            error.contains("--connect") && error.contains("terminal UI") && error.contains("usage"),
            "unexpected error for {args:?}: {error}"
        );
    }
}

#[test]
fn cli_args_errors() {
    let unknown = parse(&["--wat"]).unwrap_err();
    assert!(
        unknown.contains("--wat") && unknown.contains("usage"),
        "unexpected error: {unknown}"
    );

    let missing = parse(&["--resume"]).unwrap_err();
    assert!(
        missing.contains("--resume") && missing.contains("usage"),
        "unexpected error: {missing}"
    );

    let empty_value = parse(&["--resume="]).unwrap_err();
    assert!(empty_value.contains("--resume"), "{empty_value}");

    let positional = parse(&["extra-id"]).unwrap_err();
    assert!(
        positional.contains("extra-id") && positional.contains("usage"),
        "unexpected error: {positional}"
    );
}

#[test]
fn usage_mentions_key_pieces() {
    let text = usage();
    for needle in [
        "loom [--resume <id>]",
        "loom --app-server",
        "loom setup [--status]",
        "loom trust [status|add|revoke|list] [path]",
        "--workspace <dir>",
        "--connect <command>",
        "/model",
        "/setup [status]",
        "/new",
        "/sessions",
        "/fork",
        "/compact",
        "/quit",
        ".loom/config.toml",
        "~/.loom/config.toml",
    ] {
        assert!(text.contains(needle), "usage missing `{needle}`:\n{text}");
    }
}

#[test]
fn is_command_checks_trimmed_prefix() {
    assert!(is_command("/quit"));
    assert!(is_command("  /model gpt-4o"));
    assert!(!is_command("hello"));
    assert!(is_command(" /not a command? ")); // still starts with / after trim
    assert!(!is_command(""));
}

// ---------------------------------------------------------------------------
// Renderer
// ---------------------------------------------------------------------------

fn text_delta(delta: &str) -> AgentEvent {
    AgentEvent::MessageUpdate {
        delta: MessageDelta::TextDelta {
            index: 0,
            delta: delta.to_string(),
        },
    }
}

fn thinking_delta(delta: &str) -> AgentEvent {
    AgentEvent::MessageUpdate {
        delta: MessageDelta::ThinkingDelta {
            index: 0,
            delta: delta.to_string(),
        },
    }
}

#[test]
fn renderer_streams_text_and_message_end_adds_newline() {
    let buf = SharedBuf::new();
    let mut renderer = Renderer::new(buf.clone());
    renderer.render(&text_delta("hel"));
    assert_eq!(buf.contents(), "hel");
    renderer.render(&text_delta("lo"));
    assert_eq!(buf.contents(), "hello");
    renderer.render(&AgentEvent::MessageEnd {
        message: Message::assistant_text("hello"),
    });
    let _ = renderer.into_inner();
    assert_eq!(buf.contents(), "hello\n");
}

#[test]
fn renderer_text_ending_with_newline_not_doubled() {
    let out = render_events(&[
        text_delta("hello\n"),
        AgentEvent::MessageEnd {
            message: Message::assistant_text("hello"),
        },
    ]);
    assert_eq!(out, "hello\n");
}

#[test]
fn renderer_thinking_prefix_and_close_on_text() {
    let out = render_events(&[
        thinking_delta("hmm"),
        thinking_delta(" more"),
        text_delta("answer"),
        AgentEvent::MessageEnd {
            message: Message::assistant(vec![
                ContentBlock::thinking("hmm more"),
                ContentBlock::text("answer"),
            ]),
        },
    ]);
    assert_eq!(out, "\n[thinking] hmm more\nanswer\n");
}

#[test]
fn renderer_thinking_closes_on_block_end() {
    let out = render_events(&[
        thinking_delta("hmm"),
        AgentEvent::MessageUpdate {
            delta: MessageDelta::BlockEnd { index: 0 },
        },
        AgentEvent::MessageEnd {
            message: Message::assistant(vec![ContentBlock::thinking("hmm")]),
        },
    ]);
    assert_eq!(out, "\n[thinking] hmm\n");
}

#[test]
fn renderer_tool_call_only_message_end_is_tidy() {
    let out = render_events(&[
        AgentEvent::MessageStart {
            message: Message::assistant(vec![]),
        },
        AgentEvent::MessageUpdate {
            delta: MessageDelta::ToolCallStart {
                index: 0,
                id: "call-1".to_string(),
                name: "read".to_string(),
            },
        },
        AgentEvent::MessageUpdate {
            delta: MessageDelta::ToolCallArgsDelta {
                index: 0,
                delta: "{\"path\":\"x\"}".to_string(),
            },
        },
        AgentEvent::MessageEnd {
            message: Message::assistant(vec![ContentBlock::tool_call(
                "call-1",
                "read",
                json!({"path": "x"}),
            )]),
        },
    ]);
    assert_eq!(out, "");
}

#[test]
fn renderer_tool_start_includes_name_and_truncates_args() {
    let short = render_events(&[AgentEvent::ToolExecutionStart {
        tool_call_id: "call-1".to_string(),
        tool_name: "read".to_string(),
        arguments: json!({"path": "src/main.rs"}),
    }]);
    assert_eq!(short, "● read {\"path\":\"src/main.rs\"}\n");

    let empty = render_events(&[AgentEvent::ToolExecutionStart {
        tool_call_id: "call-2".to_string(),
        tool_name: "noop".to_string(),
        arguments: json!({}),
    }]);
    assert_eq!(empty, "● noop {}\n");

    let long_value = "a".repeat(400);
    let out = render_events(&[AgentEvent::ToolExecutionStart {
        tool_call_id: "call-3".to_string(),
        tool_name: "write".to_string(),
        arguments: json!({"path": "x", "content": long_value}),
    }]);
    assert!(out.starts_with("● write "), "{out}");
    assert!(out.ends_with('\n'));
    let args = out.trim_end_matches('\n').strip_prefix("● write ").unwrap();
    assert!(args.ends_with('…'), "{args}");
    assert_eq!(args.chars().count(), 201);
}

#[test]
fn renderer_tool_end_success_and_truncates_chars() {
    let ok = render_events(&[AgentEvent::ToolExecutionEnd {
        tool_call_id: "call-1".to_string(),
        tool_name: "read".to_string(),
        result: ToolResult::text("file contents"),
        is_error: false,
    }]);
    assert_eq!(ok, "  ✓ file contents\n");

    let long_text = "x".repeat(2500);
    let out = render_events(&[AgentEvent::ToolExecutionEnd {
        tool_call_id: "call-2".to_string(),
        tool_name: "read".to_string(),
        result: ToolResult::text(long_text),
        is_error: false,
    }]);
    assert!(out.starts_with("  ✓ "), "{out}");
    assert!(out.contains("… (truncated)"));
    let body = out
        .strip_prefix("  ✓ ")
        .unwrap()
        .strip_suffix("\n… (truncated)\n")
        .unwrap();
    assert_eq!(body.chars().count(), 2000);
}

#[test]
fn renderer_tool_end_truncates_lines() {
    let lines = (0..40)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let out = render_events(&[AgentEvent::ToolExecutionEnd {
        tool_call_id: "call-1".to_string(),
        tool_name: "bash".to_string(),
        result: ToolResult::text(lines),
        is_error: false,
    }]);
    assert!(out.starts_with("  ✓ line 0\n"), "{out}");
    assert!(out.ends_with("\n… (truncated)\n"), "{out}");
    // 30 kept lines + the truncation marker line.
    assert_eq!(out.lines().count(), 31);
    assert!(!out.contains("line 30"));
}

#[test]
fn renderer_tool_end_error_and_empty_output() {
    let err = render_events(&[AgentEvent::ToolExecutionEnd {
        tool_call_id: "call-1".to_string(),
        tool_name: "bash".to_string(),
        result: ToolResult::error("permission denied"),
        is_error: true,
    }]);
    assert_eq!(err, "  ✗ permission denied\n");

    let empty = render_events(&[AgentEvent::ToolExecutionEnd {
        tool_call_id: "call-2".to_string(),
        tool_name: "bash".to_string(),
        result: ToolResult {
            content: vec![],
            is_error: false,
            synthetic: false,
            error: None,
            failure: None,
            structured_output: None,
        },
        is_error: false,
    }]);
    assert_eq!(empty, "  ✓ (no output)\n");
}

#[test]
fn renderer_error_and_agent_end_reasons() {
    let err = render_events(&[AgentEvent::Error {
        error: LoomError::provider("boom"),
    }]);
    assert_eq!(err, "error: boom\n");

    let cancelled = render_events(&[AgentEvent::AgentEnd {
        reason: AgentEndReason::Cancelled,
    }]);
    assert_eq!(cancelled, "[cancelled]\n");

    let completed = render_events(&[AgentEvent::AgentEnd {
        reason: AgentEndReason::Completed,
    }]);
    assert_eq!(completed, "");

    let failed = render_events(&[AgentEvent::AgentEnd {
        reason: AgentEndReason::Error,
    }]);
    assert_eq!(failed, "");

    let max_turns = render_events(&[AgentEvent::AgentEnd {
        reason: AgentEndReason::MaxTurns,
    }]);
    assert_eq!(max_turns, "[stopped: max turns]\n");

    // An error after partial streaming closes the line first.
    let partial = render_events(&[
        text_delta("partial"),
        AgentEvent::Error {
            error: LoomError::provider("boom"),
        },
    ]);
    assert_eq!(partial, "partial\nerror: boom\n");
}

#[test]
fn renderer_ignores_noise_events() {
    let out = render_events(&[
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 1 },
        AgentEvent::MessageStart {
            message: Message::user("hi"),
        },
        AgentEvent::ToolExecutionUpdate {
            tool_call_id: "call-1".to_string(),
            tool_name: "bash".to_string(),
            update: json!({"chunk": "partial"}),
        },
        AgentEvent::TurnEnd { turn: 1 },
        AgentEvent::Custom(json!({"hello": "world"})),
    ]);
    assert_eq!(out, "");
}

// ---------------------------------------------------------------------------
// Slash commands
// ---------------------------------------------------------------------------

#[tokio::test]
async fn command_model_show_and_switch() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = session_in(&dir, vec![]);

    let shown = handle_command(&mut session, "/model").await.unwrap();
    assert_eq!(
        shown,
        CommandAction::Output(format!(
            "model: {} ({})",
            session.model(),
            session.provider_name()
        ))
    );
    assert!(matches!(
        &shown,
        CommandAction::Output(text) if text == "model: test-model (openai)"
    ));

    let switched = handle_command(&mut session, "/model mock-other")
        .await
        .unwrap();
    assert_eq!(
        switched,
        CommandAction::Output(format!(
            "model switched to mock-other ({})",
            session.provider_name()
        ))
    );
    assert_eq!(session.model(), "mock-other");

    let loaded = session.load_session().unwrap();
    assert!(
        loaded.entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::ModelChange { model, .. } if model == "mock-other"
        )),
        "expected a ModelChange entry for mock-other"
    );
}

#[tokio::test]
async fn command_new_and_sessions_listing() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = session_in(&dir, vec![]);
    let old_id = session.session_id().to_string();

    let action = handle_command(&mut session, "/new").await.unwrap();
    let CommandAction::Output(text) = action else {
        panic!("expected Output, got a different action");
    };
    assert!(text.starts_with("new session: "), "{text}");
    let new_id = text.strip_prefix("new session: ").unwrap().to_string();
    assert_ne!(new_id, old_id);
    assert!(!new_id.is_empty());
    assert_eq!(session.session_id(), new_id);

    let action = handle_command(&mut session, "/sessions").await.unwrap();
    let CommandAction::Output(text) = action else {
        panic!("expected Output, got a different action");
    };
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "expected two sessions:\n{text}");
    let current = lines
        .iter()
        .find(|line| line.starts_with(&format!("* {new_id}")))
        .unwrap_or_else(|| panic!("missing current session line:\n{text}"));
    let previous = lines
        .iter()
        .find(|line| line.starts_with(&format!("  {old_id}")))
        .unwrap_or_else(|| panic!("missing non-current session line:\n{text}"));
    for line in [current, previous] {
        assert!(line.contains("messages="), "{line}");
        assert!(line.contains("entries="), "{line}");
        assert!(line.contains("leaf="), "{line}");
    }
}

#[tokio::test]
async fn command_fork_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = session_in(&dir, vec![]);

    let missing = handle_command(&mut session, "/fork").await.unwrap();
    assert_eq!(
        missing,
        CommandAction::Output("usage: /fork <entry-id>".to_string())
    );

    let loaded = session.load_session().unwrap();
    let first_id = loaded.entries.first().unwrap().id.clone();
    let action = handle_command(&mut session, &format!("/fork {first_id}"))
        .await
        .unwrap();
    assert_eq!(
        action,
        CommandAction::Output(format!("forked at {first_id} (current leaf)"))
    );
    assert_eq!(
        session.load_session().unwrap().leaf.as_deref(),
        Some(first_id.as_str())
    );

    let error = handle_command(&mut session, "/fork no-such-entry")
        .await
        .unwrap_err();
    assert!(error.kind == loom_core::ErrorKind::Session, "{error:?}");
}

#[tokio::test]
async fn command_compact_nothing_and_success() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = session_in(&dir, vec![]);
    let action = handle_command(&mut session, "/compact").await.unwrap();
    assert_eq!(
        action,
        CommandAction::Output("nothing to compact".to_string())
    );

    let dir = tempfile::tempdir().unwrap();
    let summary = "s".repeat(100);
    let mut session = session_in(
        &dir,
        vec![
            text_response("r1"),
            text_response("r2"),
            text_response("r3"),
            vec![ModelEvent::Message(Message::assistant_text(summary))],
        ],
    );
    for input in ["one", "two", "three"] {
        let reason = session
            .run_turn(input, CancellationToken::new(), &mut |_: &AgentEvent| {})
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Completed);
    }
    let action = handle_command(&mut session, "/compact").await.unwrap();
    let expected_preview: String = "s".repeat(100).chars().take(80).collect();
    assert_eq!(
        action,
        CommandAction::Output(format!("compacted session: {expected_preview}"))
    );
    assert_eq!(expected_preview.chars().count(), 80);
}

#[tokio::test]
async fn command_quit_unknown_and_whitespace() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = session_in(&dir, vec![]);

    assert_eq!(
        handle_command(&mut session, "/quit").await.unwrap(),
        CommandAction::Quit
    );
    assert_eq!(
        handle_command(&mut session, "  /quit  ").await.unwrap(),
        CommandAction::Quit
    );

    let unknown = handle_command(&mut session, "/bogus arg").await.unwrap();
    match unknown {
        CommandAction::Output(text) => {
            assert!(text.contains("unknown command"), "{text}");
            assert!(text.contains("/bogus"), "{text}");
            assert!(text.contains("/model"), "{text}");
        }
        CommandAction::Quit => panic!("unknown command must not quit"),
        CommandAction::Silent => panic!("unknown command must not be silent"),
        CommandAction::Input(_) => panic!("unknown command must not run a turn"),
    }

    // Unknown explicit `/skill:<name>` returns structured NotFound consistently
    // with TUI and headless.
    let missing_skill = handle_command(&mut session, "/skill:nonexistent")
        .await
        .unwrap_err();
    assert_eq!(missing_skill.kind, loom_core::ErrorKind::NotFound);
    assert!(
        missing_skill.message.contains("unknown skill: nonexistent"),
        "{missing_skill}"
    );
}

// ---------------------------------------------------------------------------
// REPL loop
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct SharedBuf(Rc<RefCell<Vec<u8>>>);

impl SharedBuf {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(Vec::new())))
    }

    fn contents(&self) -> String {
        String::from_utf8(self.0.borrow().clone()).unwrap()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn repl_runs_commands_and_quits() {
    let dir = tempfile::tempdir().unwrap();
    let session = session_in(&dir, vec![]);
    let out = SharedBuf::new();
    let lines = stream::iter(vec!["/model".to_string(), "/quit".to_string()]);
    run_repl_with_lines(session, lines, out.clone())
        .await
        .unwrap();
    let output = out.contents();
    assert!(output.contains("loom — session"), "{output}");
    assert!(output.contains("model test-model (openai)"), "{output}");
    assert!(output.contains("model: test-model (openai)"), "{output}");
    assert!(output.contains("> "), "{output}");
}

#[tokio::test]
async fn repl_exits_cleanly_on_eof() {
    let dir = tempfile::tempdir().unwrap();
    let session = session_in(&dir, vec![]);
    let out = SharedBuf::new();
    let lines = stream::iter(vec![
        "".to_string(),
        "   ".to_string(),
        "/bogus".to_string(),
        "/model".to_string(),
    ]);
    run_repl_with_lines(session, lines, out.clone())
        .await
        .unwrap();
    let output = out.contents();
    assert!(output.contains("unknown command"), "{output}");
    assert!(output.contains("model: test-model (openai)"), "{output}");
}

#[tokio::test]
async fn repl_executes_turn_and_renders_text() {
    let dir = tempfile::tempdir().unwrap();
    let session = session_in(&dir, vec![text_response("hi there")]);
    let out = SharedBuf::new();
    let lines = stream::iter(vec!["hello".to_string()]);
    run_repl_with_lines(session, lines, out.clone())
        .await
        .unwrap();
    let output = out.contents();
    assert!(output.contains("hi there"), "{output}");
}

#[tokio::test]
async fn repl_bare_ext_reports_extensions_and_disabled_ext_rejects_subcommands() {
    let dir = tempfile::tempdir().unwrap();
    let session = session_in(&dir, vec![]);
    let out = SharedBuf::new();
    let lines = stream::iter(vec!["/ext".to_string(), "/quit".to_string()]);
    run_repl_with_lines(session, lines, out.clone())
        .await
        .unwrap();
    let output = out.contents();
    assert!(
        output.contains("generation:"),
        "bare /ext in REPL should report extensions instead of only usage: {output}"
    );
    assert!(output.contains("/ext list"), "{output}");

    // When `command:ext` is disabled, `/ext list` must not bypass into `run_ext_interactive`.
    let dir2 = tempfile::tempdir().unwrap();
    let mut disabled_config = test_config();
    disabled_config.builtins.disabled = vec!["command:ext".to_string()];
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let session2 = CodingSession::builder(dir2.path())
        .config(disabled_config)
        .provider(provider)
        .build()
        .unwrap();
    let out2 = SharedBuf::new();
    let lines2 = stream::iter(vec!["/ext list".to_string(), "/quit".to_string()]);
    run_repl_with_lines(session2, lines2, out2.clone())
        .await
        .unwrap();
    let output2 = out2.contents();
    assert!(
        output2.contains("unknown command: /ext"),
        "disabled command:ext must reject /ext list in REPL: {output2}"
    );
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn repl_preserves_extension_submit_to_model_and_expands_skills() {
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join(".loom").join("extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("cmds.lua"),
        r#"
loom.register_command{
  name = "submit-cmd",
  description = "Submit command",
  argument_hint = "<arg>",
  hidden = true,
  overrides_local = true,
  output_mode = "submit_to_model",
  execute = function(args, ctx) return "submit: " .. args end,
}
loom.register_command{
  name = "display-cmd",
  description = "Display command",
  execute = function(args, ctx) return "display: " .. args end,
}
"#,
    )
    .unwrap();
    let skill_dir = dir.path().join(".loom").join("skills").join("review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review\n---\nCheck carefully.\n",
    )
    .unwrap();

    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        trust_project: true,
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        loom_coding_agent::config::ModelOverride {
            provider: Some("openai".to_string()),
            ..Default::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(dir.path())
        .config(config)
        .provider(provider)
        .build()
        .unwrap();

    let submit_info = session
        .command_infos()
        .into_iter()
        .find(|cmd| cmd.name == "submit-cmd")
        .expect("submit-cmd registered");
    assert_eq!(
        submit_info.output_action,
        loom_protocol::results::CommandOutputAction::SubmitToModel
    );
    assert_eq!(submit_info.argument_hint.as_deref(), Some("<arg>"));
    assert!(submit_info.hidden);
    assert!(submit_info.overrides_local);

    assert_eq!(
        handle_command(&mut session, "/submit-cmd hi")
            .await
            .unwrap(),
        CommandAction::Input("submit: hi".to_string())
    );
    assert_eq!(
        handle_command(&mut session, "/display-cmd hi")
            .await
            .unwrap(),
        CommandAction::Output("display: hi".to_string())
    );
    match handle_command(&mut session, "/review src/main.rs")
        .await
        .unwrap()
    {
        CommandAction::Input(expanded) => {
            assert!(
                expanded.contains(&skill_dir.display().to_string()),
                "{expanded}"
            );
            assert!(expanded.contains("Check carefully."), "{expanded}");
            assert!(expanded.contains("src/main.rs"), "{expanded}");
        }
        other => panic!("expected CommandAction::Input, got {other:?}"),
    }
}

#[tokio::test]
async fn repl_handles_builtin_extension_resource_and_continue_commands() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = session_in(&dir, vec![]);

    match handle_command(&mut session, "/extensions").await.unwrap() {
        CommandAction::Output(text) => assert!(text.contains("generation:"), "{text}"),
        other => panic!("expected Output for /extensions, got {other:?}"),
    }
    match handle_command(&mut session, "/reload-extensions")
        .await
        .unwrap()
    {
        CommandAction::Output(text) => {
            assert!(
                text.contains("extensions reloaded") || text.contains("extensions unchanged"),
                "{text}"
            )
        }
        other => panic!("expected Output for /reload-extensions, got {other:?}"),
    }
    match handle_command(&mut session, "/reload-resources")
        .await
        .unwrap()
    {
        CommandAction::Output(text) => assert!(text.contains("resources"), "{text}"),
        other => panic!("expected Output for /reload-resources, got {other:?}"),
    }
    match handle_command(&mut session, "/continue").await.unwrap() {
        CommandAction::Input(note) => assert!(note.contains("interrupted"), "{note}"),
        other => panic!("expected Input for /continue, got {other:?}"),
    }
    assert_eq!(
        handle_command(&mut session, "/continue check step 2")
            .await
            .unwrap(),
        CommandAction::Input("check step 2".to_string())
    );
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn repl_silent_command_output_action_prints_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join(".loom").join("extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("silent.lua"),
        r#"
loom.register_command{
  name = "quiet",
  output_mode = "silent",
  execute = function(args, ctx) return "hidden" end,
}
"#,
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::builder(dir.path())
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    let out = SharedBuf::new();
    let lines = stream::iter(vec!["/quiet".to_string(), "/quit".to_string()]);
    run_repl_with_lines(session, lines, out.clone())
        .await
        .unwrap();
    let output = out.contents();
    assert!(
        !output.contains("hidden"),
        "silent command must not print output in REPL: {output}"
    );
    let after_prompt = output.split_once("> ").map(|(_, rest)| rest).unwrap_or("");
    assert!(
        !after_prompt.starts_with('\n'),
        "silent command must not emit a blank line in REPL: {output:?}"
    );
}
