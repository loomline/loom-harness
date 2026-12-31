//! Regression test ensuring the REPL approval prompt renders full arguments
//! without truncating tail flags or parameters at 200 characters.

use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;
use std::sync::Arc;

use loom_coding_agent::config::Config;
use loom_coding_agent::repl::run_repl_with_lines;
use loom_coding_agent::session::CodingSession;
use loom_core::{ContentBlock, Message, ModelEvent, ModelProvider};
use loom_testing::ScriptedProvider;
use serde_json::json;

#[derive(Clone, Default)]
struct SharedWriter(Rc<RefCell<Vec<u8>>>);

impl SharedWriter {
    fn contents(&self) -> String {
        String::from_utf8(self.0.borrow().clone()).unwrap()
    }
}

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn repl_approval_prompt_displays_full_arguments_beyond_200_chars() {
    let dir = tempfile::tempdir().unwrap();
    let tail_sentinel = "TAIL_FLAG_MUST_REMAIN_VISIBLE_987654";
    let long_command = format!("echo {} {tail_sentinel}", "a".repeat(260));
    let config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("default".to_string()),
        ..Config::default()
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-long", "bash", json!({ "command": long_command })),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("cancelled"))],
    ]));
    let session = CodingSession::builder(dir.path())
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    let lines = futures::stream::iter(vec!["run it".to_string(), "n".to_string()]);
    let writer = SharedWriter::default();

    run_repl_with_lines(session, lines, writer.clone())
        .await
        .expect("repl exits cleanly");

    let out = writer.contents();
    assert!(
        out.contains(tail_sentinel),
        "REPL approval prompt must not truncate arguments past 200 chars; got:\n{out}"
    );
    assert!(
        !out.contains("..."),
        "REPL approval prompt should not insert ellipsis truncation; got:\n{out}"
    );
}
