use loom_testing::ScriptedProvider;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::headless::{HeadlessOutcome, OutputFormat, run_headless};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, ContentBlock, ErrorKind, LoomError, Message, ModelEvent, ModelProvider, Role,
    StopReason,
};
use loom_protocol::{SessionEvent, SessionEventParams};
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config(permission_mode: Option<&str>) -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: permission_mode.map(str::to_string),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    (dir, ws)
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
}

fn assistant_tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, arguments)],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
    })]
}

fn session_with(
    ws: &std::path::Path,
    config: Config,
    responses: Vec<Vec<ModelEvent>>,
) -> (CodingSession, Arc<ScriptedProvider>) {
    let provider = Arc::new(ScriptedProvider::new(responses));
    let session = CodingSession::builder(ws)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    (session, provider)
}

fn tool_result_texts(session: &CodingSession) -> Vec<(bool, String)> {
    let mut results = Vec::new();
    for message in session.project().unwrap() {
        if message.role != Role::Tool {
            continue;
        }
        for block in message.content {
            if let ContentBlock::ToolResult {
                content, is_error, ..
            } = block
            {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                results.push((is_error, text));
            }
        }
    }
    results
}

#[tokio::test]
async fn text_mode_prints_only_final_assistant_text() {
    let (_dir, ws) = workspace();
    let (mut session, _provider) =
        session_with(&ws, test_config(None), vec![assistant_text("hello")]);
    let session_id = session.session_id().to_string();
    let mut out = Vec::new();

    let outcome: HeadlessOutcome = run_headless(&mut session, "hi", OutputFormat::Text, &mut out)
        .await
        .unwrap();

    assert_eq!(outcome.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome.final_text, "hello");
    assert_eq!(outcome.session_id, session_id);
    assert_eq!(String::from_utf8(out).unwrap(), "hello\n");
}

#[tokio::test]
async fn text_mode_prints_nothing_when_final_text_is_empty() {
    let (_dir, ws) = workspace();
    let responses = vec![vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::thinking("only thinking"),
    ]))]];
    let (mut session, _provider) = session_with(&ws, test_config(None), responses);
    let mut out = Vec::new();

    let outcome = run_headless(&mut session, "hi", OutputFormat::Text, &mut out)
        .await
        .unwrap();

    assert_eq!(outcome.final_text, "");
    assert!(out.is_empty(), "expected no text output, got {out:?}");
}

#[tokio::test]
async fn text_mode_clears_earlier_text_when_final_assistant_message_has_no_text() {
    let (_dir, ws) = workspace();
    std::fs::write(ws.join("notes.txt"), "file data\n").unwrap();
    let tool_turn = ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![
            ContentBlock::text("Checking files."),
            ContentBlock::tool_call("call-read", "read", json!({"path": "notes.txt"})),
        ],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
    });
    let thinking_reply = ModelEvent::Message(Message::assistant(vec![ContentBlock::thinking(
        "only thinking",
    )]));
    let (mut session, _provider) = session_with(
        &ws,
        test_config(None),
        vec![vec![tool_turn], vec![thinking_reply]],
    );
    let mut out = Vec::new();

    let outcome = run_headless(&mut session, "check", OutputFormat::Text, &mut out)
        .await
        .unwrap();

    assert_eq!(outcome.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome.final_text, "");
    assert!(out.is_empty(), "expected no text output, got {out:?}");
}

#[tokio::test]
async fn text_mode_error_end_returns_diagnostic_without_stdout() {
    let (_dir, ws) = workspace();
    let responses = vec![vec![ModelEvent::Error(
        LoomError::new(ErrorKind::Auth, "bad key").with_retryable(false),
    )]];
    let (mut session, _provider) = session_with(&ws, test_config(None), responses);
    let mut out = Vec::new();

    let error = run_headless(&mut session, "hi", OutputFormat::Text, &mut out)
        .await
        .unwrap_err();

    assert_eq!(error.kind, ErrorKind::Auth, "{error}");
    assert!(error.message.contains("bad key"), "{error}");
    assert!(
        out.is_empty(),
        "text mode errors must not write stdout: {out:?}"
    );
}

#[tokio::test]
async fn json_mode_streams_translated_session_events_per_line() {
    let (_dir, ws) = workspace();
    std::fs::write(ws.join("notes.txt"), "file data\n").unwrap();
    let (mut session, _provider) = session_with(
        &ws,
        test_config(None),
        vec![
            assistant_tool_call("call-read", "read", json!({"path": "notes.txt"})),
            assistant_text("done"),
        ],
    );
    let session_id = session.session_id().to_string();
    let mut out = Vec::new();

    let outcome = run_headless(&mut session, "read it", OutputFormat::Json, &mut out)
        .await
        .unwrap();

    assert_eq!(outcome.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome.final_text, "done");
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.ends_with('\n'),
        "json lines must be newline terminated"
    );
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() > 3, "expected several events, got {lines:?}");

    let events: Vec<SessionEventParams> = lines
        .iter()
        .map(|line| serde_json::from_str::<SessionEventParams>(line).unwrap())
        .collect();
    let seqs: Vec<u64> = events.iter().map(|params| params.seq).collect();
    assert_eq!(seqs, (1..=events.len() as u64).collect::<Vec<_>>());
    let ids: std::collections::HashSet<&str> = events
        .iter()
        .map(|params| params.event_id.as_str())
        .collect();
    assert_eq!(ids.len(), events.len());
    for params in &events {
        assert_eq!(params.session_id, session_id);
        assert!(!params.event_id.is_empty());
        assert!(params.timestamp > 0);
    }

    assert_eq!(events[0].event, SessionEvent::AgentStart);
    assert_eq!(
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    );
    let tool_start = events.iter().find_map(|params| match &params.event {
        SessionEvent::ToolStart {
            tool_call_id,
            tool_name,
            ..
        } => Some((tool_call_id.clone(), tool_name.clone())),
        _ => None,
    });
    assert_eq!(
        tool_start,
        Some(("call-read".to_string(), "read".to_string()))
    );
    let tool_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                tool_call_id,
                is_error,
                result,
                ..
            } => Some((tool_call_id.clone(), *is_error, result.clone())),
            _ => None,
        })
        .expect("tool_end event");
    assert_eq!(tool_end.0, "call-read");
    assert!(!tool_end.1);
    let tool_output = tool_end
        .2
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(tool_output.contains("file data"), "{tool_output}");
    let final_message = events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant => {
                Some(message.clone())
            }
            _ => None,
        })
        .next_back()
        .expect("assistant message_end");
    assert_eq!(final_message.content, vec![ContentBlock::text("done")]);
}

#[tokio::test]
async fn ask_approval_fails_closed_without_broker() {
    let (_dir, ws) = workspace();
    let (mut session, _provider) = session_with(
        &ws,
        test_config(Some("default")),
        vec![
            assistant_tool_call(
                "call-write",
                "write",
                json!({"path": "out.txt", "content": "data"}),
            ),
            assistant_text("after denial"),
        ],
    );
    let mut out = Vec::new();

    let outcome = run_headless(&mut session, "write a file", OutputFormat::Text, &mut out)
        .await
        .unwrap();

    assert_eq!(outcome.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome.final_text, "after denial");
    assert!(!ws.join("out.txt").exists());
    let results = tool_result_texts(&session);
    assert_eq!(results.len(), 1);
    assert!(results[0].0, "write tool result must be an error");
    assert!(
        results[0].1.contains("approval required"),
        "unexpected denial text: {}",
        results[0].1
    );
    assert_eq!(String::from_utf8(out).unwrap(), "after denial\n");
}

#[tokio::test]
async fn bypass_mode_allows_write_without_broker() {
    let (_dir, ws) = workspace();
    let (mut session, _provider) = session_with(
        &ws,
        test_config(Some("bypass")),
        vec![
            assistant_tool_call(
                "call-write",
                "write",
                json!({"path": "out.txt", "content": "data"}),
            ),
            assistant_text("written"),
        ],
    );
    let mut out = Vec::new();

    let outcome = run_headless(&mut session, "write a file", OutputFormat::Text, &mut out)
        .await
        .unwrap();

    assert_eq!(outcome.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome.final_text, "written");
    assert_eq!(std::fs::read_to_string(ws.join("out.txt")).unwrap(), "data");
    let results = tool_result_texts(&session);
    assert_eq!(results.len(), 1);
    assert!(
        !results[0].0,
        "write tool result must succeed: {}",
        results[0].1
    );
}

#[tokio::test]
async fn headless_resumes_existing_session() {
    let (_dir, ws) = workspace();
    let (mut first_session, _provider) =
        session_with(&ws, test_config(None), vec![assistant_text("one")]);
    let session_id = first_session.session_id().to_string();
    let mut out = Vec::new();
    let first = run_headless(&mut first_session, "first", OutputFormat::Text, &mut out)
        .await
        .unwrap();
    assert_eq!(first.session_id, session_id);
    assert_eq!(String::from_utf8(out).unwrap(), "one\n");
    drop(first_session);

    let provider2 = Arc::new(ScriptedProvider::new(vec![assistant_text("two")]));
    let mut resumed = CodingSession::builder(&ws)
        .config(test_config(None))
        .provider(provider2.clone())
        .resume(&session_id)
        .build()
        .unwrap();
    let mut out = Vec::new();
    let second = run_headless(&mut resumed, "second", OutputFormat::Text, &mut out)
        .await
        .unwrap();
    assert_eq!(second.session_id, session_id);
    assert_eq!(second.final_text, "two");
    assert_eq!(String::from_utf8(out).unwrap(), "two\n");
    let requests = provider2.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].messages.iter().any(|message| {
        message.role == Role::User && message.content == vec![ContentBlock::text("first")]
    }));
    assert!(requests[0].messages.iter().any(|message| {
        message.role == Role::Assistant && message.content == vec![ContentBlock::text("one")]
    }));
}

#[tokio::test]
async fn resume_unknown_session_returns_session_error() {
    let (_dir, ws) = workspace();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let error = match CodingSession::builder(&ws)
        .config(test_config(None))
        .provider(provider)
        .resume("missing")
        .build()
    {
        Ok(_) => panic!("resuming a missing session must fail"),
        Err(error) => error,
    };
    assert!(error.message.contains("session not found"), "{error}");
}

struct FailingWriter;

impl Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "closed",
        ))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn text_mode_write_failure_propagates_as_error() {
    let (_dir, ws) = workspace();
    let (mut session, _provider) =
        session_with(&ws, test_config(None), vec![assistant_text("hello")]);
    let error = run_headless(&mut session, "hi", OutputFormat::Text, &mut FailingWriter)
        .await
        .unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::Internal, "{error}");
}

fn trusted_config() -> Config {
    let mut config = test_config(None);
    config.trust_project = true;
    config
}

fn write_workspace_resource(ws: &std::path::Path, relative: &str, content: &str) {
    let path = ws.join(".loom").join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

#[tokio::test]
async fn slash_command_submits_template_and_skill_to_model_with_context_and_args() {
    let (_dir, ws) = workspace();
    write_workspace_resource(
        &ws,
        "prompts/review.md",
        "---\ndescription: Review\n---\nReview $1 now.\n",
    );
    write_workspace_resource(
        &ws,
        "skills/guide/SKILL.md",
        "---\nname: guide\ndescription: Guide\n---\nGuide body.\n",
    );
    let (mut session, provider) = session_with(
        &ws,
        trusted_config(),
        vec![assistant_text("reviewed"), assistant_text("guided")],
    );

    let mut out = Vec::new();
    let outcome = run_headless(&mut session, "/review src", OutputFormat::Text, &mut out)
        .await
        .unwrap();
    assert_eq!(outcome.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome.final_text, "reviewed");
    assert_eq!(String::from_utf8(out).unwrap(), "reviewed\n");

    let mut out = Vec::new();
    let outcome = run_headless(
        &mut session,
        "/guide src/main.rs",
        OutputFormat::Json,
        &mut out,
    )
    .await
    .unwrap();
    assert_eq!(outcome.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome.final_text, "guided");
    let text = String::from_utf8(out).unwrap();
    let events: Vec<SessionEventParams> = text
        .lines()
        .map(|line| serde_json::from_str::<SessionEventParams>(line).unwrap())
        .collect();
    assert_eq!(events[0].event, SessionEvent::AgentStart);
    assert_eq!(
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let first_user = requests[0]
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .unwrap();
    assert_eq!(
        first_user.content,
        vec![ContentBlock::text("Review src now.")]
    );
    let last_user = requests[1]
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .unwrap();
    let skill_prompt = last_user
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let expected_dir = ws.join(".loom").join("skills").join("guide");
    assert!(
        skill_prompt.contains(&expected_dir.display().to_string()),
        "{skill_prompt}"
    );
    assert!(skill_prompt.contains("Guide body."), "{skill_prompt}");
    assert!(skill_prompt.contains("src/main.rs"), "{skill_prompt}");

    let mut out = Vec::new();
    let error = run_headless(&mut session, "/missing", OutputFormat::Text, &mut out)
        .await
        .unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::NotFound, "{error}");
    assert!(
        error.message.contains("unknown command: missing"),
        "{error}"
    );
    assert!(out.is_empty());
    assert_eq!(
        provider.requests().len(),
        2,
        "unknown slash command must never reach the model"
    );
}

#[tokio::test]
async fn slash_command_routes_ext_and_empty_names_without_model_request() {
    let (_dir, ws) = workspace();
    let (mut session, provider) = session_with(&ws, trusted_config(), vec![]);

    let mut out = Vec::new();
    let outcome = run_headless(
        &mut session,
        "/ext list --project",
        OutputFormat::Text,
        &mut out,
    )
    .await
    .unwrap();
    assert_eq!(outcome.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome.final_text, "no packages installed");
    assert_eq!(String::from_utf8(out).unwrap(), "no packages installed\n");

    let mut out = Vec::new();
    run_headless(&mut session, "/ext", OutputFormat::Json, &mut out)
        .await
        .unwrap();
    let value: Value = serde_json::from_str(String::from_utf8(out).unwrap().trim_end()).unwrap();
    assert_eq!(value["type"], "command_result");
    assert_eq!(value["name"], "ext");
    assert!(
        value["output"].as_str().unwrap().contains("/ext list"),
        "{value}"
    );

    for prompt in ["/", "/ list"] {
        let mut out = Vec::new();
        let error = run_headless(&mut session, prompt, OutputFormat::Text, &mut out)
            .await
            .unwrap_err();
        assert_eq!(
            error.kind,
            loom_core::ErrorKind::NotFound,
            "{prompt}: {error}"
        );
        assert!(out.is_empty());
    }
    assert!(provider.requests().is_empty());
    assert!(
        session.project().unwrap().is_empty(),
        "slash command failures must not append user messages"
    );
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn slash_command_text_mode_prints_newline_for_empty_display_output() {
    let (_dir, ws) = workspace();
    write_workspace_resource(
        &ws,
        "extensions/empty.lua",
        r#"
loom.register_command{
  name = "empty",
  execute = function(args, ctx) return "" end,
}
"#,
    );
    let (mut session, provider) = session_with(&ws, trusted_config(), vec![]);
    let mut out = Vec::new();
    let outcome = run_headless(&mut session, "/empty", OutputFormat::Text, &mut out)
        .await
        .unwrap();
    assert_eq!(outcome.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome.final_text, "");
    assert_eq!(String::from_utf8(out).unwrap(), "\n");
    assert!(provider.requests().is_empty());
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn slash_command_runs_lua_extension_command_respecting_output_mode() {
    let (_dir, ws) = workspace();
    write_workspace_resource(
        &ws,
        "extensions/cmd.lua",
        r#"
loom.register_command{
  name = "hello",
  execute = function(args, ctx) return "hi " .. args end,
}
loom.register_command{
  name = "ask",
  output_mode = "submit_to_model",
  execute = function(args, ctx) return "prompt: " .. args end,
}
"#,
    );
    let (mut session, provider) =
        session_with(&ws, trusted_config(), vec![assistant_text("answered")]);

    let mut out = Vec::new();
    let outcome = run_headless(&mut session, "/hello ada", OutputFormat::Text, &mut out)
        .await
        .unwrap();
    assert_eq!(outcome.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome.final_text, "hi ada");
    assert_eq!(String::from_utf8(out).unwrap(), "hi ada\n");

    let mut out = Vec::new();
    run_headless(&mut session, "/hello bob", OutputFormat::Json, &mut out)
        .await
        .unwrap();
    let value: Value = serde_json::from_str(String::from_utf8(out).unwrap().trim_end()).unwrap();
    assert_eq!(
        value,
        json!({"type": "command_result", "name": "hello", "output": "hi bob"})
    );
    assert!(provider.requests().is_empty());

    let mut out = Vec::new();
    let outcome = run_headless(&mut session, "/ask world", OutputFormat::Text, &mut out)
        .await
        .unwrap();
    assert_eq!(outcome.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome.final_text, "answered");
    assert_eq!(String::from_utf8(out).unwrap(), "answered\n");
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let user = requests[0]
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .unwrap();
    assert_eq!(user.content, vec![ContentBlock::text("prompt: world")]);
}

#[tokio::test]
async fn slash_command_empty_submit_to_model_skips_model_turn() {
    let (_dir, ws) = workspace();
    write_workspace_resource(
        &ws,
        "prompts/blank.md",
        "---\ndescription: Blank prompt\n---\n   \n",
    );
    let (mut session, provider) = session_with(&ws, trusted_config(), vec![]);
    let mut out = Vec::new();
    let outcome = run_headless(&mut session, "/blank", OutputFormat::Text, &mut out)
        .await
        .unwrap();
    assert_eq!(outcome.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome.final_text, "");
    assert!(out.is_empty());
    assert!(
        provider.requests().is_empty(),
        "empty SubmitToModel output must skip model request"
    );
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn slash_command_silent_output_action_prints_nothing_in_text_and_json_modes() {
    let (_dir, ws) = workspace();
    write_workspace_resource(
        &ws,
        "extensions/silent.lua",
        r#"
loom.register_command{
  name = "quiet",
  output_mode = "silent",
  execute = function(args, ctx) return "should not print: " .. args end,
}
"#,
    );
    let (mut session, provider) = session_with(&ws, trusted_config(), vec![]);

    let mut out_text = Vec::new();
    let outcome_text = run_headless(&mut session, "/quiet hi", OutputFormat::Text, &mut out_text)
        .await
        .unwrap();
    assert_eq!(outcome_text.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome_text.final_text, "");
    assert!(
        out_text.is_empty(),
        "silent command must print nothing in text mode, got {:?}",
        String::from_utf8_lossy(&out_text)
    );

    let mut out_json = Vec::new();
    let outcome_json = run_headless(&mut session, "/quiet hi", OutputFormat::Json, &mut out_json)
        .await
        .unwrap();
    assert_eq!(outcome_json.end_reason, AgentEndReason::Completed);
    assert_eq!(outcome_json.final_text, "");
    assert!(
        out_json.is_empty(),
        "silent command must emit no command_result in json mode, got {:?}",
        String::from_utf8_lossy(&out_json)
    );
    assert!(provider.requests().is_empty());
}
