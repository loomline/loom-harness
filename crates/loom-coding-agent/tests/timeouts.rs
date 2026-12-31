use loom_testing::ScriptedProvider;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_coding_agent::config::{Config, ModelOverride, ToolsSettings};
use loom_coding_agent::session::CodingSession;
use loom_coding_agent::tools::TimeoutTool;
use loom_core::{
    AgentEndReason, CancellationToken, ExecutionMode, Message, ModelEvent, Role, Tool, ToolContext,
    ToolResult,
};
use serde_json::{Value, json};
use tempfile::tempdir;

struct SlowTool {
    timeout: Option<Duration>,
}

#[async_trait]
impl Tool for SlowTool {
    fn name(&self) -> &str {
        "slow"
    }

    fn description(&self) -> &str {
        "test tool with an inner timeout"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("executed {}", args["x"]))
    }
}

fn ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".into(),
        tool_name: name.into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

#[tokio::test]
async fn timeout_tool_overrides_or_preserves_timeout_and_delegates() {
    let inner: Arc<dyn Tool> = Arc::new(SlowTool {
        timeout: Some(Duration::from_secs(5)),
    });

    let overridden = TimeoutTool::new(inner.clone(), Some(Duration::from_secs(1)));
    assert_eq!(overridden.timeout(), Some(Duration::from_secs(1)));
    assert_eq!(overridden.name(), "slow");
    assert_eq!(overridden.description(), "test tool with an inner timeout");
    assert_eq!(overridden.parameters(), json!({"type": "object"}));
    assert_eq!(overridden.execution_mode(), ExecutionMode::Sequential);
    assert!(overridden.is_read_only());
    assert!(!overridden.is_concurrency_safe());
    assert!(Arc::ptr_eq(overridden.inner(), &inner));

    let preserved = TimeoutTool::new(inner, None);
    assert_eq!(preserved.timeout(), Some(Duration::from_secs(5)));

    let no_timeout_inner: Arc<dyn Tool> = Arc::new(SlowTool { timeout: None });
    assert_eq!(
        TimeoutTool::new(no_timeout_inner, Some(Duration::from_secs(2))).timeout(),
        Some(Duration::from_secs(2))
    );

    let result = overridden.execute(json!({"x": 7}), ctx("slow")).await;
    assert!(!result.is_error);
    let text: String = result
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "executed 7");
}

fn test_config(tools: ToolsSettings) -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..Config::default()
    };
    config.tools = tools;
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

#[tokio::test]
async fn configured_default_timeout_turns_hung_tool_into_error_result() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = test_config(ToolsSettings {
        default_timeout_ms: Some(50),
        timeouts: Default::default(),
        active_groups: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            loom_core::ContentBlock::tool_call("call_sleep", "bash", json!({"command": "sleep 5"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let cancel = CancellationToken::new();
    let mut events = Vec::new();
    let reason = session
        .run_turn("sleep", cancel, &mut |event| events.push(event.clone()))
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 2);

    let projected = session.project().unwrap();
    let tool_message = projected
        .iter()
        .find(|message| message.role == Role::Tool)
        .expect("tool result message");
    let is_error = tool_message.content.iter().any(|block| match block {
        loom_core::ContentBlock::ToolResult { is_error, .. } => *is_error,
        _ => false,
    });
    assert!(is_error, "{tool_message:?}");
    let text: String = tool_message
        .content
        .iter()
        .map(|block| format!("{block:?}"))
        .collect();
    assert!(text.contains("timed out"), "{text}");
}

#[tokio::test]
async fn per_tool_timeout_overrides_default_for_that_tool_only() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = test_config(ToolsSettings {
        default_timeout_ms: Some(50),
        timeouts: [("bash".to_string(), 5000)].into_iter().collect(),
        active_groups: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            loom_core::ContentBlock::tool_call(
                "call_echo",
                "bash",
                json!({"command": "sleep 0.15; printf ok"}),
            ),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let cancel = CancellationToken::new();
    let reason = session.run_turn("echo", cancel, &mut |_| {}).await.unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let projected = session.project().unwrap();
    let tool_message = projected
        .iter()
        .find(|message| message.role == Role::Tool)
        .expect("tool result message");
    let text = format!("{:?}", tool_message.content);
    assert!(text.contains("ok"), "{text}");
    assert!(!text.contains("timed out"), "{text}");
}
