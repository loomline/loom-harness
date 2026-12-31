#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{CancellationToken, ContentBlock, Message, ModelEvent, ToolContext};
use loom_session::SessionEntry;
use loom_testing::{MemorySessionStore, ScriptedProvider};

use super::extension_ecosystem_common::test_config;

pub fn config_dir_for(workspace: &Path) -> PathBuf {
    let dir = workspace.parent().unwrap().join("config-dir");
    fs::create_dir_all(&dir).unwrap();
    dir
}

pub fn make_session(
    workspace: &Path,
    responses: Vec<Vec<ModelEvent>>,
) -> (
    CodingSession,
    Arc<ScriptedProvider>,
    Arc<MemorySessionStore>,
    SessionOptions,
) {
    let store = Arc::new(MemorySessionStore::new());
    let options = SessionOptions::new()
        .with_session_store(store.clone())
        .with_config_dir(config_dir_for(workspace));
    let provider = Arc::new(ScriptedProvider::new(responses));
    let session = CodingSession::builder(workspace)
        .config(test_config())
        .provider(provider.clone())
        .options(options.clone())
        .build()
        .unwrap();
    (session, provider, store, options)
}

pub fn find_entry(session: &CodingSession, id: &str) -> SessionEntry {
    session
        .load_session()
        .unwrap()
        .entries
        .into_iter()
        .find(|entry| entry.id == id)
        .unwrap_or_else(|| panic!("entry {id} not found"))
}

pub fn text_messages(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|text| !text.is_empty())
        .collect()
}

pub fn message_with_text<'a>(messages: &'a [Message], needle: &str) -> &'a Message {
    messages
        .iter()
        .find(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text { text } if text.contains(needle)))
        })
        .unwrap_or_else(|| panic!("message containing `{needle}` not found"))
}

pub fn tool_ctx(tool_name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

pub fn tool_text(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
    }
}
