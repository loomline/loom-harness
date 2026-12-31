use loom_testing::ScriptedProvider;
use std::cell::RefCell;
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::Context;

use futures::stream;
use loom_coding_agent::approval::ChannelUserInputBroker;
use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::repl::run_repl_with_lines_mode;
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, InteractionKind,
    InteractionResolution, LoomError, Message, ModelEvent, Role, StopReason, UserInputBroker,
};
use loom_session::{EntryKind, FileSessionStore, SessionStore, pending_interactions};
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("default".to_string()),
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

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
}

fn assistant_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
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

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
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

fn tool_result_blocks(messages: &[Message]) -> Vec<(bool, String)> {
    messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Some((*is_error, text))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn repl_ask_user_prints_prompt_and_returns_answer_to_model() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call(
            "call_ask",
            "ask_user",
            json!({"question": "Which file?", "options": ["a.rs", "b.rs"]}),
        ),
        assistant_text("done"),
    ]));
    let session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();
    let out = SharedBuf::new();
    let commands = stream::iter(vec![
        "do it".to_string(),
        "a.rs".to_string(),
        "/quit".to_string(),
    ]);
    run_repl_with_lines_mode(session, commands, out.clone(), false)
        .await
        .unwrap();
    let output = out.contents();
    assert!(
        output.contains("Which file?\n- a.rs\n- b.rs\n> "),
        "missing user-input prompt:\n{output}"
    );
    assert!(output.contains("done"), "{output}");

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let results = tool_result_blocks(&requests[1].messages);
    assert_eq!(results.len(), 1);
    assert!(!results[0].0, "{}", results[0].1);
    assert!(results[0].1.contains("a.rs"), "{}", results[0].1);

    let loaded = FileSessionStore::new(sessions_dir(&workspace))
        .load(&session_id)
        .unwrap();
    let pending = loaded
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::PendingInteraction { interaction }
                if matches!(interaction.kind, InteractionKind::UserInput { .. }) =>
            {
                Some(interaction.clone())
            }
            _ => None,
        })
        .expect("pending user-input interaction entry");
    match &pending.kind {
        InteractionKind::UserInput {
            prompt, options, ..
        } => {
            assert_eq!(prompt, "Which file?\n- a.rs\n- b.rs");
            assert!(options.is_empty());
        }
        other => panic!("unexpected interaction kind: {other:?}"),
    }
    let resolution = loaded
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::InteractionResolved {
                interaction_id,
                resolution,
            } if *interaction_id == pending.id => Some(resolution.clone()),
            _ => None,
        })
        .expect("resolved user-input interaction entry");
    assert_eq!(resolution, InteractionResolution::answered("a.rs"));
    assert!(pending_interactions(&loaded).unwrap().is_empty());
}

#[tokio::test]
async fn ask_user_without_broker_returns_tool_error_and_loop_continues() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_call("call_ask", "ask_user", json!({"question": "Ready?"})),
        assistant_text("after"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();
    let cancel = CancellationToken::new();
    let mut events = Vec::new();
    let reason = session
        .run_turn("ask something", cancel, &mut |event: &AgentEvent| {
            events.push(event.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let results = tool_result_blocks(&requests[1].messages);
    assert_eq!(results.len(), 1);
    assert!(results[0].0, "{}", results[0].1);
    assert!(
        results[0]
            .1
            .contains("no interactive client available to answer questions"),
        "{}",
        results[0].1
    );
    assert!(
        session
            .project()
            .unwrap()
            .contains(&Message::assistant_text("after"))
    );
}

#[tokio::test]
async fn channel_user_input_broker_persists_pending_and_denied_resolution() {
    let (_dir, workspace) = make_workspace();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
    let session = store.create().unwrap();
    let session_id = Arc::new(Mutex::new(session.id.clone()));
    let (broker, mut rx) = ChannelUserInputBroker::new(store.clone(), session_id);

    let prompt_fut = broker.request_user_input("Which file?");
    let (prompt, result) = tokio::join!(
        async {
            let request = rx.recv().await.expect("user input request");
            let prompt = request.prompt.clone();
            let _ = request
                .respond_to
                .send(Err("no input available".to_string()));
            prompt
        },
        prompt_fut
    );
    assert_eq!(prompt, "Which file?");
    let error: LoomError = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::ToolError);
    assert_eq!(error.message, "no input available");

    let loaded = store.load(&session.id).unwrap();
    let pending = loaded
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::PendingInteraction { interaction } => Some(interaction.clone()),
            _ => None,
        })
        .expect("pending interaction entry");
    assert_eq!(
        pending.kind,
        InteractionKind::UserInput {
            prompt: "Which file?".to_string(),
            options: Vec::new(),
            option_descriptions: Vec::new(),
            multi_select: false,
            questions: Vec::new(),
        }
    );
    let resolution = loaded
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::InteractionResolved {
                interaction_id,
                resolution,
            } if *interaction_id == pending.id => Some(resolution.clone()),
            _ => None,
        })
        .expect("resolved interaction entry");
    assert_eq!(
        resolution,
        InteractionResolution::denied(Some("no input available".to_string()))
    );
    assert!(pending_interactions(&loaded).unwrap().is_empty());
}

#[tokio::test]
async fn cancelled_user_input_request_resolves_pending_interaction_as_denied() {
    let (_dir, workspace) = make_workspace();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
    let created = store.create().unwrap();
    let session_id = Arc::new(Mutex::new(created.id.clone()));
    let (broker, mut rx) = ChannelUserInputBroker::new(store.clone(), session_id);
    let mut prompt_fut = broker.request_user_input("Which file?");
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(prompt_fut.as_mut().poll(&mut cx).is_pending());

    let request = rx.try_recv().expect("user input forwarded to client");
    let interaction_id = request.interaction_id.clone();
    let loaded = store.load(&created.id).unwrap();
    assert_eq!(pending_interactions(&loaded).unwrap().len(), 1);

    drop(prompt_fut);

    let loaded = store.load(&created.id).unwrap();
    assert!(pending_interactions(&loaded).unwrap().is_empty());
    assert_eq!(
        loaded.entries.iter().find_map(|entry| match &entry.kind {
            EntryKind::InteractionResolved {
                interaction_id: id,
                resolution,
            } if *id == interaction_id => Some(resolution.clone()),
            _ => None,
        }),
        Some(InteractionResolution::denied(Some("cancelled".to_string())))
    );
}
