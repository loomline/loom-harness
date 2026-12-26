use std::path::Path;

use loom_core::event::{AgentEndReason, ModelEvent};
use loom_core::message::{ContentBlock, Message, StopReason};
use loom_runtime::EpochSwitchReason;
use serde::Deserialize;
use serde_json::Value;

use crate::error::EvalError;

/// One eval scenario loaded from a TOML file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub name: String,
    pub prompt: String,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub max_turns: Option<usize>,
    pub responses: Vec<ResponseSpec>,
    #[serde(default)]
    pub expect: Expect,
}

/// One scripted model response: optional assistant text plus tool calls.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseSpec {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallSpec>,
}

/// One tool call emitted by a scripted response.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCallSpec {
    pub name: String,
    /// Explicit call id; omitted ids become deterministic `call_1`, `call_2`, ...
    #[serde(default)]
    pub id: Option<String>,
    /// Inline TOML table converted to a JSON object; defaults to `{}`.
    #[serde(default)]
    pub arguments: Option<Value>,
}

/// Assertions checked against the observed agent run.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    #[serde(default)]
    pub end_reason: Option<AgentEndReason>,
    #[serde(default)]
    pub final_text_equals: Option<String>,
    #[serde(default)]
    pub final_text_contains: Option<Vec<String>>,
    /// Expected tool-call name sequence, in invocation order.
    #[serde(default)]
    pub tool_calls: Option<Vec<String>>,
    #[serde(default)]
    pub tool_error_count: Option<usize>,
    #[serde(default)]
    pub request_count: Option<usize>,
    /// Maximum estimated total input tokens allowed on any recorded `ModelRequest`.
    #[serde(default)]
    pub max_input_tokens: Option<usize>,
    /// Maximum estimated tokens allowed in `ModelRequest::ephemeral_tail` (S3)
    /// on any recorded request.
    #[serde(default)]
    pub max_s3_tokens: Option<usize>,
    /// Maximum allowed unexpected S0-S2 prefix divergences across consecutive
    /// recorded requests outside compaction re-projection epochs.
    #[serde(default)]
    pub max_non_epoch_prefix_divergences: Option<usize>,
    /// Substrings that must appear in at least one recorded request's S3
    /// (`ephemeral_tail`) text.
    #[serde(default)]
    pub require_s3_contains: Vec<String>,
    /// Substrings that must appear in at least one recorded non-synthetic error
    /// tool result (`is_error == true && !synthetic`).
    #[serde(default)]
    pub require_error_tail_contains: Vec<String>,
    /// When `Some(true)`, asserts that wire provenance envelopes
    /// (`[context-item source=...]` ... `[/context-item]`) appear on S3 items.
    /// When `Some(false)`, asserts that no S3 item carries the provenance tag.
    #[serde(default)]
    pub require_wire_provenance: Option<bool>,
    /// Substrings forbidden from appearing in any recorded request's S0
    /// (`system`) prompt.
    #[serde(default)]
    pub forbid_s0_contains: Vec<String>,
    /// Minimum warm prefix cache hit ratio (`0.0..=1.0`) simulated across
    /// recorded requests via `loom_testing::cache_sim`.
    #[serde(default)]
    pub min_warm_cache_hit_ratio: Option<f64>,
    /// Maximum `ContextReport::total_estimated_tokens` allowed on any recorded report.
    #[serde(default)]
    pub max_total_estimated_tokens: Option<usize>,
    /// Minimum `ContextReport::context_epoch` that must be reached across recorded reports.
    #[serde(default)]
    pub min_context_epoch: Option<u64>,
    /// Maximum `ContextReport::context_epoch` allowed on any recorded report.
    #[serde(default)]
    pub max_context_epoch: Option<u64>,
    /// `EpochSwitchReason` variants that must appear in at least one recorded report.
    #[serde(default)]
    pub expect_epoch_switch_reason: Vec<EpochSwitchReason>,
    /// `ContextReport::s3_sources` entries that must appear in at least one recorded report.
    #[serde(default)]
    pub require_s3_source: Vec<String>,
    /// Maximum number of recorded reports allowed to carry `first_unexpected_divergence`.
    #[serde(default)]
    pub max_unexpected_divergences: Option<usize>,
    /// Minimum cumulative `ContextReport::s3_dropped_count` across recorded reports.
    #[serde(default)]
    pub min_s3_dropped_count: Option<usize>,
    /// Minimum cumulative `ContextReport::s3_trimmed_count` across recorded reports.
    #[serde(default)]
    pub min_s3_trimmed_count: Option<usize>,
}

/// Load and validate a scenario from a TOML file.
pub fn load_scenario(path: &Path) -> Result<Scenario, EvalError> {
    let source = std::fs::read_to_string(path).map_err(|source| EvalError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    parse_with_path(&source, Some(path))
}

/// Parse and validate a scenario from TOML source.
pub fn parse_scenario(source: &str) -> Result<Scenario, EvalError> {
    parse_with_path(source, None)
}

fn parse_with_path(source: &str, path: Option<&Path>) -> Result<Scenario, EvalError> {
    let scenario: Scenario = toml::from_str(source).map_err(|error| EvalError::Parse {
        path: path.map(Path::to_path_buf),
        message: error.to_string(),
    })?;
    scenario.validate().map_err(|message| EvalError::Invalid {
        path: path.map(Path::to_path_buf),
        message,
    })?;
    Ok(scenario)
}

impl Scenario {
    /// Check structural constraints the TOML shape alone cannot express.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("scenario name must not be empty".to_string());
        }
        if self.responses.is_empty() {
            return Err("scenario must define at least one [[responses]] entry".to_string());
        }
        for (index, response) in self.responses.iter().enumerate() {
            let position = index + 1;
            if response.text.is_none() && response.tool_calls.is_empty() {
                return Err(format!(
                    "response {position} must define text or tool_calls"
                ));
            }
            for (call_index, call) in response.tool_calls.iter().enumerate() {
                let call_position = call_index + 1;
                if call.name.trim().is_empty() {
                    return Err(format!(
                        "response {position} tool call {call_position} must have a non-empty name"
                    ));
                }
                if let Some(id) = &call.id
                    && id.trim().is_empty()
                {
                    return Err(format!(
                        "response {position} tool call {call_position} id must not be empty"
                    ));
                }
                if let Some(arguments) = &call.arguments
                    && !arguments.is_object()
                {
                    return Err(format!(
                        "response {position} tool call {call_position} arguments must be a table"
                    ));
                }
            }
        }
        if let Some(ratio) = self.expect.min_warm_cache_hit_ratio
            && (!ratio.is_finite() || !(0.0..=1.0).contains(&ratio))
        {
            return Err(format!(
                "expect.min_warm_cache_hit_ratio must be finite and within 0.0..=1.0, got {ratio}"
            ));
        }
        if let (Some(min_epoch), Some(max_epoch)) =
            (self.expect.min_context_epoch, self.expect.max_context_epoch)
            && min_epoch > max_epoch
        {
            return Err(format!(
                "expect.min_context_epoch ({min_epoch}) must not exceed expect.max_context_epoch ({max_epoch})"
            ));
        }
        Ok(())
    }

    /// Convert scripted responses into the event batches `ScriptedProvider` consumes.
    pub(crate) fn to_scripted_responses(&self) -> Result<Vec<Vec<ModelEvent>>, EvalError> {
        self.validate().map_err(|message| EvalError::Invalid {
            path: None,
            message,
        })?;

        let mut used_ids: std::collections::HashSet<String> = self
            .responses
            .iter()
            .flat_map(|response| response.tool_calls.iter())
            .filter_map(|call| call.id.clone())
            .collect();
        let mut generated_id = 1usize;
        let mut responses = Vec::with_capacity(self.responses.len());
        for response in &self.responses {
            let mut events = Vec::new();
            let mut content = Vec::new();
            if let Some(text) = &response.text {
                events.push(ModelEvent::TextDelta {
                    index: 0,
                    delta: text.clone(),
                });
                content.push(ContentBlock::text(text.clone()));
            }
            for call in &response.tool_calls {
                let id = match &call.id {
                    Some(id) => id.clone(),
                    None => {
                        // Skip ids claimed by explicit calls anywhere in the
                        // scenario so generated ids stay unique.
                        loop {
                            let candidate = format!("call_{generated_id}");
                            generated_id += 1;
                            if used_ids.insert(candidate.clone()) {
                                break candidate;
                            }
                        }
                    }
                };
                let arguments = call
                    .arguments
                    .clone()
                    .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
                content.push(ContentBlock::tool_call(id, call.name.clone(), arguments));
            }
            let mut message = Message::assistant(content);
            message.stop_reason = Some(if response.tool_calls.is_empty() {
                StopReason::EndTurn
            } else {
                StopReason::ToolUse
            });
            events.push(ModelEvent::Message(message));
            responses.push(events);
        }
        Ok(responses)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call_ids(scenario: &Scenario) -> Vec<String> {
        scenario
            .to_scripted_responses()
            .unwrap()
            .into_iter()
            .flat_map(|events| events.into_iter())
            .flat_map(|event| match event {
                ModelEvent::Message(message) => message
                    .content
                    .into_iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolCall { id, .. } => Some(id),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect()
    }

    #[test]
    fn generated_tool_call_ids_do_not_collide_with_explicit_ids() {
        let scenario = parse_scenario(
            r#"
name = "explicit id"
prompt = "go"

[[responses]]
[[responses.tool_calls]]
name = "echo"
id = "call_1"
[[responses.tool_calls]]
name = "echo"
"#,
        )
        .unwrap();
        let ids = call_ids(&scenario);
        assert_eq!(ids, vec!["call_1", "call_2"], "{ids:?}");

        let scenario = parse_scenario(
            r#"
name = "late explicit id"
prompt = "go"

[[responses]]
[[responses.tool_calls]]
name = "echo"

[[responses]]
[[responses.tool_calls]]
name = "echo"
id = "call_1"
"#,
        )
        .unwrap();
        let ids = call_ids(&scenario);
        assert_eq!(ids, vec!["call_2", "call_1"], "{ids:?}");
    }
}
