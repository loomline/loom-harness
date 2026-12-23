#[path = "../subagent_support/mod.rs"]
mod subagent_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_coding_agent::config::{Config, SubagentDefinitionConfig};
use loom_coding_agent::permission::PlanModeState;
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_coding_agent::tools::{SendMessageTool, StopSubagentTool};
use loom_coding_agent::{
    CodingPermissionSnapshot, SendMessageOutcome, SubagentContext, SubagentHost,
};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, HookRegistry, ModelParams, ModelProvider,
    PermissionMode, Role, Tool, ToolContext, Toolkit,
};
use loom_resources::ResourceSet;
use loom_session::{
    EntryKind, FileSessionStore, SessionStore, SubagentNotificationKind, latest_prompt_snapshot,
};
use loom_subagent::{ChildSessionMode, ChildSessionSpec, ChildState};
use loom_testing::ScriptedProvider;
use serde_json::json;

use subagent_support::{
    RoutingProvider, add_child_model_definition, assistant_text, child_metadata, child_session_id,
    definition_config, load_entries, notification_entries, run, session_entries, status_records,
    test_config, tool_call, tool_names, tool_result_text, user_texts, wait_for_notification,
    wait_for_notification_count, wait_until, workspace,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn background_config() -> Config {
    let mut config = test_config();
    add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        definition_config("background worker", Some("child-model"), None, vec![]),
    );
    config
}

fn parent_child_links(entries: &[EntryKind], child_id: &str) -> usize {
    entries
        .iter()
        .filter(|entry| matches!(
            entry,
            EntryKind::Custom {
                namespace: Some(namespace),
                data
            } if namespace == "subagent"
                && data.get("record").is_none()
                && data.get("child_session_id").and_then(|value| value.as_str()) == Some(child_id)
        ))
        .count()
}

mod scoping_and_nesting;
mod send_and_resume;
