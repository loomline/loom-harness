#[path = "../subagent_support/mod.rs"]
mod subagent_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use loom_coding_agent::ADVISORY_WAKE_TURN_LIMIT;
use loom_coding_agent::config::{
    CompactionSettings, Config, RetrySettings, SubagentBudgetSettings, build_catalog,
    validate_subagent_config,
};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, Message, ModelEvent, ModelProvider,
    ModelRequest, Usage,
};
use loom_session::{EntryKind, SubagentNotificationKind};
use loom_testing::ScriptedProvider;

use subagent_support::{
    RoutingProvider, add_child_model_definition, assistant_calls, load_entries,
    notification_entries, run, session_entries, test_config, tool_call, tool_result_text,
    user_texts, wait_for_notification, wait_for_notification_count, wait_until, worker_definition,
    workspace,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn budget_settings(
    enabled: bool,
    enforce_limit: bool,
    limit_tokens: Option<u64>,
    reminders: Option<Vec<u64>>,
) -> SubagentBudgetSettings {
    SubagentBudgetSettings {
        enabled: Some(enabled),
        enforce_limit: Some(enforce_limit),
        limit_tokens,
        reminder_at_remaining_tokens: reminders,
        sampling_token_weight: None,
        prefill_token_weight: None,
    }
}

fn budget_config(enforce: bool, limit: u64, reminders: Vec<u64>) -> Config {
    let mut config = test_config();
    config.subagent.budget = Some(budget_settings(
        true,
        enforce,
        Some(limit),
        (!reminders.is_empty()).then_some(reminders),
    ));
    config
}

fn usage_text(text: &str, input: u64, output: u64) -> Vec<ModelEvent> {
    let mut message = Message::assistant_text(text);
    message.usage = Some(Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    });
    vec![ModelEvent::Message(message)]
}

fn usage_text_with_units(text: &str, input: u64, output: u64, units: f64) -> Vec<ModelEvent> {
    let mut message = Message::assistant_text(text);
    message.usage = Some(Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: Some(units),
        reasoning_tokens: None,
    });
    vec![ModelEvent::Message(message)]
}

fn reminder_message(request: &ModelRequest) -> Option<String> {
    assert!(
        !user_texts(request)
            .into_iter()
            .any(|text| text.contains("<rollout_budget>")),
        "budget reminder must live in S3 ephemeral_tail, never S2 messages"
    );
    request
        .ephemeral_tail
        .iter()
        .find(|message| {
            message.provenance.as_ref().is_some_and(|p| {
                p.source == "coding_agent:rollout_budget" && p.kind == "budget_reminder"
            })
        })
        .map(subagent_support::all_text)
}

fn expects_reminder(remaining: u64) -> String {
    format!(
        "[context-item source=\"coding_agent:rollout_budget\" trust=\"trusted\" kind=\"budget_reminder\"]\n<rollout_budget> You have {remaining} weighted tokens left in the shared session token budget. </rollout_budget>\n[/context-item]"
    )
}

fn contains_reminder_text(entries: &[EntryKind]) -> bool {
    entries
        .iter()
        .any(|entry| format!("{entry:?}").contains("<rollout_budget>"))
}

mod accounting;
mod wakes;
