use loom_testing::ScriptedProvider;
use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;

use futures::stream;
use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::repl::{run_repl_with_lines, run_repl_with_lines_mode};
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_core::{ContentBlock, Message, ModelEvent, Role, StopReason};
use loom_session::{FileSessionStore, SessionStore};
use serde_json::json;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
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

fn assistant_tool_call(id: &str, name: &str, arguments: serde_json::Value) -> Vec<ModelEvent> {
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

/// Stream that releases each line only after the REPL has printed its next
/// prompt. With an eagerly-ready stream (e.g. `stream::iter`), the REPL's
/// `tokio::select!` legitimately consumes later lines as steering/cancel input
/// while a turn is still running, making the sequential transcript racy.
fn prompt_gated_lines(buf: SharedBuf, lines: Vec<String>) -> impl futures::Stream<Item = String> {
    let state = Rc::new(RefCell::new((lines, 0usize)));
    stream::poll_fn(move |_cx| {
        let mut guard = state.borrow_mut();
        let (lines, next) = &mut *guard;
        if *next >= lines.len() {
            return Poll::Ready(None);
        }
        let prompt_count = buf.contents().matches("> ").count();
        if prompt_count > *next {
            let line = lines[*next].clone();
            *next += 1;
            Poll::Ready(Some(line))
        } else {
            Poll::Pending
        }
    })
}

fn text_of(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text { text } => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

#[tokio::test]
async fn repl_end_to_end_with_mock_model() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![
            ModelEvent::TextDelta {
                index: 0,
                delta: "po".to_string(),
            },
            ModelEvent::TextDelta {
                index: 0,
                delta: "ng".to_string(),
            },
            ModelEvent::Message(Message::assistant_text("pong")),
        ],
        assistant_tool_call("call_bash", "bash", json!({"command": "echo hi"})),
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();

    let out = SharedBuf::new();
    let lines = prompt_gated_lines(
        out.clone(),
        vec![
            "ping".to_string(),
            "run echo".to_string(),
            "/sessions".to_string(),
            "/model".to_string(),
            "/quit".to_string(),
        ],
    );
    run_repl_with_lines(session, lines, out.clone())
        .await
        .unwrap();
    let output = out.contents();

    // Banner with session id.
    assert!(
        output.contains(&format!("loom — session {session_id}")),
        "banner missing session id:\n{output}"
    );
    // Streamed "po" + "ng" deltas rendered as "pong".
    assert!(output.contains("pong"), "missing streamed text:\n{output}");
    // Bash tool line and its output.
    assert!(
        output.contains("● bash"),
        "missing bash tool line:\n{output}"
    );
    assert!(output.contains("✓ hi"), "missing bash output:\n{output}");
    // /sessions lists the current session with a `*`.
    assert!(
        output.contains(&format!("* {session_id}")),
        "/sessions listing missing current session:\n{output}"
    );
    assert!(
        output.contains("messages="),
        "listing missing counts:\n{output}"
    );
    // /model shows the active model/provider.
    assert!(
        output.contains("model: test-model (openai)"),
        "missing /model output:\n{output}"
    );
    // The REPL exited cleanly on /quit and reported no errors.
    assert!(
        !output.contains("error:"),
        "unexpected error output:\n{output}"
    );
    assert!(
        !output.contains("(queued steering input)"),
        "unexpected steering:\n{output}"
    );

    // Verify the persisted transcript.
    let store = FileSessionStore::new(sessions_dir(&workspace));
    let reloaded = store.load(&session_id).unwrap();
    let projected = reloaded.project().unwrap();
    assert_eq!(projected.len(), 6, "projected: {projected:?}");
    assert_eq!(projected[0], Message::user("ping"));
    assert_eq!(projected[1], Message::assistant_text("pong"));
    assert_eq!(projected[2], Message::user("run echo"));
    assert_eq!(projected[3].role, Role::Assistant);
    match &projected[3].content[0] {
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
            ..
        } => {
            assert_eq!(id, "call_bash");
            assert_eq!(name, "bash");
            assert_eq!(arguments, &json!({"command": "echo hi"}));
        }
        other => panic!("expected tool call, got {other:?}"),
    }
    assert_eq!(projected[4].role, Role::Tool);
    let tool_text = match &projected[4].content[0] {
        ContentBlock::ToolResult {
            content, is_error, ..
        } => {
            assert!(!is_error);
            assert_eq!(content.len(), 1);
            text_of(&content[0])
        }
        other => panic!("expected tool result, got {other:?}"),
    };
    assert!(tool_text.contains("hi"), "tool result: {tool_text}");
    assert_eq!(projected[5], Message::assistant_text("done"));
}

#[tokio::test]
async fn sequential_mode_runs_piped_lines_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "pong".to_string(),
        },
        ModelEvent::Message(Message::assistant_text("pong")),
    ]]));
    let session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let out = SharedBuf::new();
    // An eagerly-ready stream would race into steering in concurrent mode; in
    // sequential mode (piped stdin) every line must be processed in order after
    // the turn completes.
    let lines = stream::iter(vec![
        "ping".to_string(),
        "/model".to_string(),
        "/quit".to_string(),
    ]);
    run_repl_with_lines_mode(session, lines, out.clone(), false)
        .await
        .unwrap();
    let output = out.contents();
    assert!(output.contains("pong"), "missing streamed text:\n{output}");
    assert!(
        output.contains("model: test-model (openai)"),
        "piped /model was not processed after the turn:\n{output}"
    );
    assert!(
        !output.contains("(queued steering input)"),
        "unexpected steering:\n{output}"
    );
    assert!(
        !output.contains("[cancelled]"),
        "queued /quit cancelled the turn:\n{output}"
    );
}
