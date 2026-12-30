mod app_server_support;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use app_server_support::{
    create_session, spawn_server, test_config, text_prompt, tool_call_response, wait_idle,
};
use loom_coding_agent::config::{Config, ModelOverride};
use loom_core::{
    ContentBlock, InteractionKind, InteractionResolution, Message, ModelEvent, Role, StopReason,
    Usage,
};
use loom_protocol::SessionEvent;
use loom_protocol::events::{ContextUsage, SessionInfo};
use serde_json::json;
use tempfile::tempdir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self {
            _lock: lock,
            saved: Vec::new(),
        }
    }

    fn set(&mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) {
        let previous = std::env::var_os(key);
        self.saved.push((key, previous));
        // SAFETY: every test in this binary serializes environment access
        // through `ENV_LOCK`.
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.saved.drain(..).rev() {
            // SAFETY: every test in this binary serializes environment access
            // through `ENV_LOCK`.
            unsafe {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    (dir, ws)
}

fn default_mode_config() -> Config {
    let mut config = test_config();
    config.permission_mode = Some("default".to_string());
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(64_000),
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn text_response_with_usage(text: &str, input_tokens: u64) -> Vec<ModelEvent> {
    let mut message = Message::assistant_text(text);
    message.stop_reason = Some(StopReason::EndTurn);
    message.usage = Some(Usage {
        input_tokens,
        output_tokens: 5,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    });
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(message),
    ]
}

async fn wait_for_interaction(
    client: &mut app_server_support::Client,
) -> loom_core::PendingInteraction {
    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::InteractionPending { .. }))
        .await;
    events
        .into_iter()
        .rev()
        .find_map(|params| match params.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction),
            _ => None,
        })
        .expect("interaction_pending")
}

fn assert_only_write_rule(workspace: &Path, config_dir: &Path) {
    let layout = loom_coding_agent::config::workspace_layout_with_config_dir(workspace, config_dir);
    let path = layout.state_dir().join("grants.json");
    let store = loom_runtime::FileGrantStore::new(&path);
    let rules = loom_runtime::GrantStore::load_rules(&store).unwrap();
    assert_eq!(rules.len(), 1, "{rules:?}");
    let rule = &rules[0];
    assert_eq!(rule.tool, "write");
    assert_eq!(rule.path.as_deref(), Some("note.txt"));
}

#[tokio::test]
async fn approved_always_persists_rule_auto_allows_next_write_and_reports_state() {
    let (_dir, ws) = workspace();
    let home = tempdir().unwrap();
    let config_dir = home.path().join(".config/loom");
    let config_path = config_dir.join("config.toml");
    let mut env = EnvGuard::new();
    env.set("HOME", home.path());
    env.set("LOOM_CONFIG_DIR", &config_dir);

    let provider: Arc<dyn loom_core::ModelProvider> =
        Arc::new(loom_testing::ScriptedProvider::new(vec![
            tool_call_response(
                "call-write-1",
                "write",
                json!({"path": "note.txt", "content": "first\n"}),
            ),
            text_response_with_usage("wrote first", 20),
            tool_call_response(
                "call-write-2",
                "write",
                json!({"path": "note.txt", "content": "second\n"}),
            ),
            text_response_with_usage("wrote second", 40),
        ]));
    let (mut client, _handle) = spawn_server(&ws, default_mode_config(), Some(provider));
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let created = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let info: SessionInfo =
        serde_json::from_value(created["snapshot"]["info"].clone()).expect("snapshot info");
    assert_eq!(info.model.as_deref(), Some("test-model"));
    assert_eq!(info.permission_mode.as_deref(), Some("default"));
    assert_eq!(info.thinking_level, None);
    assert_eq!(info.context, None);

    let thinking = client
        .call(
            "session/set_thinking",
            json!({"session_id": session_id, "level": "high"}),
        )
        .await;
    assert_eq!(thinking["thinking_level"], "high");
    let changed = client
        .events_until(|params| matches!(params.event, SessionEvent::StateChanged { .. }))
        .await;
    match changed.last().unwrap().event.clone() {
        SessionEvent::StateChanged { info } => {
            assert_eq!(info.thinking_level.as_deref(), Some("high"));
        }
        other => panic!("expected state_changed, got {other:?}"),
    }

    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "write a note", "follow_up"),
        )
        .await;
    let interaction = wait_for_interaction(&mut client).await;
    assert!(matches!(
        &interaction.kind,
        InteractionKind::ToolApproval { call_id, tool_name, .. }
            if call_id == "call-write-1" && tool_name == "write"
    ));
    assert!(!ws.join("note.txt").exists());
    assert!(
        !config_path.exists(),
        "no rule is written before the decision"
    );
    let interaction_id = interaction.id.clone();
    let resolved = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved_always"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");

    let events = client.until_agent_end().await;
    assert!(events.iter().any(|params| {
        params.event
            == SessionEvent::InteractionResolved {
                interaction_id: interaction_id.clone(),
                resolution: InteractionResolution::ApprovedAlways,
            }
    }));
    assert_eq!(
        std::fs::read_to_string(ws.join("note.txt")).unwrap(),
        "first\n"
    );
    assert_only_write_rule(&ws, &config_dir);
    assert!(
        !config_path.exists(),
        "scoped approvals must persist to the project grant store, not user config"
    );
    wait_idle(&mut client, &session_id).await;

    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "write it again", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;
    assert!(
        !events
            .iter()
            .any(|params| matches!(params.event, SessionEvent::InteractionPending { .. })),
        "remembered approval must skip the pending interaction: {events:?}"
    );
    assert!(events.iter().any(|params| {
        matches!(
            &params.event,
            SessionEvent::TurnEnd {
                context: Some(ContextUsage {
                    prompt_tokens: 40,
                    context_window: 64_000,
                    ..
                }),
                ..
            }
        )
    }));
    assert_eq!(
        std::fs::read_to_string(ws.join("note.txt")).unwrap(),
        "second\n"
    );
    assert_only_write_rule(&ws, &config_dir);

    let loaded = wait_idle(&mut client, &session_id).await;
    let info: SessionInfo = serde_json::from_value(loaded["info"].clone()).expect("snapshot info");
    assert_eq!(info.thinking_level.as_deref(), Some("high"));
    assert_eq!(
        info.context,
        Some(ContextUsage {
            prompt_tokens: 40,
            context_window: 64_000,
            prev_prompt_tokens: Some(20),
            ..Default::default()
        })
    );
    let tool_calls: Vec<String> = loaded["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| -> Option<String> {
            let message: Message = serde_json::from_value(entry["message"].clone()).ok()?;
            if message.role != Role::Assistant {
                return None;
            }
            message.content.into_iter().find_map(|block| match block {
                ContentBlock::ToolCall { id, .. } => Some(id),
                _ => None,
            })
        })
        .collect();
    assert_eq!(tool_calls, vec!["call-write-1", "call-write-2"]);
}
