use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::error::LoomError;
use crate::hooks::PendingBoundaryEntry;
use crate::message::{Message, ToolResult};

/// Why compaction was requested. Carried into the handler so apps can log or
/// budget differently for proactive checks, overflow recovery, and explicit
/// user-triggered compaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CompactionTrigger {
    Threshold { estimated_tokens: usize },
    Overflow { attempt: usize },
    Manual,
}

/// Wire delta for [`AgentEvent::MessageUpdate`]. `index` is the content block
/// index so streaming consumers can route deltas to the right block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageDelta {
    TextDelta {
        index: usize,
        delta: String,
    },
    ThinkingDelta {
        index: usize,
        delta: String,
    },
    SignatureDelta {
        index: usize,
        delta: String,
    },
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallArgsDelta {
        index: usize,
        delta: String,
    },
    BlockEnd {
        index: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryOutcome {
    Succeeded,
    Exhausted,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionOutcome {
    Compacted,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    TextDelta {
        index: usize,
        delta: String,
    },
    ThinkingDelta {
        index: usize,
        delta: String,
    },
    SignatureDelta {
        index: usize,
        delta: String,
    },
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallArgsDelta {
        index: usize,
        delta: String,
    },
    BlockEnd {
        index: usize,
    },
    RetryStart {
        attempt: u32,
        delay_ms: u64,
        reason: LoomError,
    },
    RetryEnd {
        attempt: u32,
        outcome: RetryOutcome,
    },
    CompactionStart {
        trigger: CompactionTrigger,
    },
    CompactionEnd {
        trigger: CompactionTrigger,
        outcome: CompactionOutcome,
        error: Option<LoomError>,
    },
    /// Replacement working transcript produced by a compaction handler. The
    /// agent loop applies it to its working messages so later turns in the
    /// same run continue from the compacted transcript.
    ContextReplaced {
        messages: Vec<Message>,
    },
    Message(Message),
    Error(LoomError),
}

impl ModelEvent {
    pub fn to_delta(&self) -> Option<MessageDelta> {
        match self {
            ModelEvent::TextDelta { index, delta } => Some(MessageDelta::TextDelta {
                index: *index,
                delta: delta.clone(),
            }),
            ModelEvent::ThinkingDelta { index, delta } => Some(MessageDelta::ThinkingDelta {
                index: *index,
                delta: delta.clone(),
            }),
            ModelEvent::SignatureDelta { index, delta } => Some(MessageDelta::SignatureDelta {
                index: *index,
                delta: delta.clone(),
            }),
            ModelEvent::ToolCallStart { index, id, name } => Some(MessageDelta::ToolCallStart {
                index: *index,
                id: id.clone(),
                name: name.clone(),
            }),
            ModelEvent::ToolCallArgsDelta { index, delta } => {
                Some(MessageDelta::ToolCallArgsDelta {
                    index: *index,
                    delta: delta.clone(),
                })
            }
            ModelEvent::BlockEnd { index } => Some(MessageDelta::BlockEnd { index: *index }),
            ModelEvent::RetryStart { .. }
            | ModelEvent::RetryEnd { .. }
            | ModelEvent::CompactionStart { .. }
            | ModelEvent::CompactionEnd { .. }
            | ModelEvent::ContextReplaced { .. }
            | ModelEvent::Message(_)
            | ModelEvent::Error(_) => None,
        }
    }
}

fn value_to_object<T: Serialize>(tag: &str, value: &T) -> Result<Map<String, Value>, String> {
    let mut map = match serde_json::to_value(value).map_err(|e| e.to_string())? {
        Value::Object(map) => map,
        other => return Err(format!("expected object for {tag}, got {other}")),
    };
    map.insert("type".to_string(), Value::String(tag.to_string()));
    Ok(map)
}

fn take_field<T: DeserializeOwned, E: serde::de::Error>(
    map: &mut Map<String, Value>,
    key: &str,
) -> Result<T, E> {
    let value = map
        .remove(key)
        .ok_or_else(|| E::custom(format!("missing field `{key}`")))?;
    serde_json::from_value(value).map_err(E::custom)
}

fn take_optional_field<T: DeserializeOwned, E: serde::de::Error>(
    map: &mut Map<String, Value>,
    key: &str,
) -> Result<Option<T>, E> {
    match map.remove(key) {
        Some(Value::Null) | None => Ok(None),
        Some(value) => serde_json::from_value(value).map(Some).map_err(E::custom),
    }
}

impl Serialize for ModelEvent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let map = match self {
            ModelEvent::TextDelta { index, delta } => {
                let mut m = Map::new();
                m.insert("type".into(), "text_delta".into());
                m.insert("index".into(), (*index).into());
                m.insert("delta".into(), delta.clone().into());
                m
            }
            ModelEvent::ThinkingDelta { index, delta } => {
                let mut m = Map::new();
                m.insert("type".into(), "thinking_delta".into());
                m.insert("index".into(), (*index).into());
                m.insert("delta".into(), delta.clone().into());
                m
            }
            ModelEvent::SignatureDelta { index, delta } => {
                let mut m = Map::new();
                m.insert("type".into(), "signature_delta".into());
                m.insert("index".into(), (*index).into());
                m.insert("delta".into(), delta.clone().into());
                m
            }
            ModelEvent::ToolCallStart { index, id, name } => {
                let mut m = Map::new();
                m.insert("type".into(), "tool_call_start".into());
                m.insert("index".into(), (*index).into());
                m.insert("id".into(), id.clone().into());
                m.insert("name".into(), name.clone().into());
                m
            }
            ModelEvent::ToolCallArgsDelta { index, delta } => {
                let mut m = Map::new();
                m.insert("type".into(), "tool_call_args_delta".into());
                m.insert("index".into(), (*index).into());
                m.insert("delta".into(), delta.clone().into());
                m
            }
            ModelEvent::BlockEnd { index } => {
                let mut m = Map::new();
                m.insert("type".into(), "block_end".into());
                m.insert("index".into(), (*index).into());
                m
            }
            ModelEvent::RetryStart {
                attempt,
                delay_ms,
                reason,
            } => {
                let mut m = Map::new();
                m.insert("type".into(), "retry_start".into());
                m.insert("attempt".into(), (*attempt).into());
                m.insert("delay_ms".into(), (*delay_ms).into());
                m.insert(
                    "reason".into(),
                    serde_json::to_value(reason).map_err(serde::ser::Error::custom)?,
                );
                m
            }
            ModelEvent::RetryEnd { attempt, outcome } => {
                let mut m = Map::new();
                m.insert("type".into(), "retry_end".into());
                m.insert("attempt".into(), (*attempt).into());
                m.insert(
                    "outcome".into(),
                    serde_json::to_value(outcome).map_err(serde::ser::Error::custom)?,
                );
                m
            }
            ModelEvent::CompactionStart { trigger } => {
                let mut m = Map::new();
                m.insert("type".into(), "compaction_start".into());
                m.insert(
                    "trigger".into(),
                    serde_json::to_value(trigger).map_err(serde::ser::Error::custom)?,
                );
                m
            }
            ModelEvent::CompactionEnd {
                trigger,
                outcome,
                error,
            } => {
                let mut m = Map::new();
                m.insert("type".into(), "compaction_end".into());
                m.insert(
                    "trigger".into(),
                    serde_json::to_value(trigger).map_err(serde::ser::Error::custom)?,
                );
                m.insert(
                    "outcome".into(),
                    serde_json::to_value(outcome).map_err(serde::ser::Error::custom)?,
                );
                if let Some(error) = error {
                    m.insert(
                        "error".into(),
                        serde_json::to_value(error).map_err(serde::ser::Error::custom)?,
                    );
                }
                m
            }
            ModelEvent::ContextReplaced { messages } => {
                let mut m = Map::new();
                m.insert("type".into(), "context_replaced".into());
                m.insert(
                    "messages".into(),
                    serde_json::to_value(messages).map_err(serde::ser::Error::custom)?,
                );
                m
            }
            ModelEvent::Message(message) => {
                value_to_object("message", message).map_err(serde::ser::Error::custom)?
            }
            ModelEvent::Error(error) => {
                let mut m = Map::new();
                m.insert("type".into(), "error".into());
                m.insert(
                    "error".into(),
                    serde_json::to_value(error).map_err(serde::ser::Error::custom)?,
                );
                m
            }
        };
        map.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ModelEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let Value::Object(mut map) = value else {
            return Err(serde::de::Error::custom("expected object for ModelEvent"));
        };
        let tag = match map.remove("type") {
            Some(Value::String(tag)) => tag,
            _ => return Err(serde::de::Error::missing_field("type")),
        };
        match tag.as_str() {
            "text_delta" => Ok(ModelEvent::TextDelta {
                index: take_field(&mut map, "index")?,
                delta: take_field(&mut map, "delta")?,
            }),
            "thinking_delta" => Ok(ModelEvent::ThinkingDelta {
                index: take_field(&mut map, "index")?,
                delta: take_field(&mut map, "delta")?,
            }),
            "signature_delta" => Ok(ModelEvent::SignatureDelta {
                index: take_field(&mut map, "index")?,
                delta: take_field(&mut map, "delta")?,
            }),
            "tool_call_start" => Ok(ModelEvent::ToolCallStart {
                index: take_field(&mut map, "index")?,
                id: take_field(&mut map, "id")?,
                name: take_field(&mut map, "name")?,
            }),
            "tool_call_args_delta" => Ok(ModelEvent::ToolCallArgsDelta {
                index: take_field(&mut map, "index")?,
                delta: take_field(&mut map, "delta")?,
            }),
            "block_end" => Ok(ModelEvent::BlockEnd {
                index: take_field(&mut map, "index")?,
            }),
            "retry_start" => Ok(ModelEvent::RetryStart {
                attempt: take_field(&mut map, "attempt")?,
                delay_ms: take_field(&mut map, "delay_ms")?,
                reason: take_field(&mut map, "reason")?,
            }),
            "retry_end" => Ok(ModelEvent::RetryEnd {
                attempt: take_field(&mut map, "attempt")?,
                outcome: take_field(&mut map, "outcome")?,
            }),
            "compaction_start" => Ok(ModelEvent::CompactionStart {
                trigger: take_field(&mut map, "trigger")?,
            }),
            "compaction_end" => Ok(ModelEvent::CompactionEnd {
                trigger: take_field(&mut map, "trigger")?,
                outcome: take_field(&mut map, "outcome")?,
                error: take_optional_field(&mut map, "error")?,
            }),
            "context_replaced" => Ok(ModelEvent::ContextReplaced {
                messages: take_field(&mut map, "messages")?,
            }),
            "message" => {
                let message: Message =
                    serde_json::from_value(Value::Object(map)).map_err(serde::de::Error::custom)?;
                Ok(ModelEvent::Message(message))
            }
            "error" => Ok(ModelEvent::Error(take_field(&mut map, "error")?)),
            other => Err(serde::de::Error::custom(format!(
                "unknown ModelEvent type: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentEndReason {
    Completed,
    Cancelled,
    Error,
    MaxTurns,
    Suspended,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    AgentStart,
    TurnStart {
        turn: usize,
    },
    MessageStart {
        message: Message,
    },
    MessageUpdate {
        delta: MessageDelta,
    },
    MessageEnd {
        message: Message,
    },
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        arguments: Value,
    },
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        update: Value,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: ToolResult,
        is_error: bool,
    },
    RetryStart {
        attempt: u32,
        delay_ms: u64,
        reason: LoomError,
    },
    RetryEnd {
        attempt: u32,
        outcome: RetryOutcome,
    },
    CompactionStart {
        trigger: CompactionTrigger,
    },
    CompactionEnd {
        trigger: CompactionTrigger,
        outcome: CompactionOutcome,
        error: Option<LoomError>,
    },
    TurnEnd {
        turn: usize,
    },
    BoundaryEntries {
        entries: Vec<PendingBoundaryEntry>,
    },
    AgentEnd {
        reason: AgentEndReason,
    },
    Error {
        error: LoomError,
    },
    Custom(Value),
}

impl Serialize for AgentEvent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = Map::new();
        match self {
            AgentEvent::AgentStart => {
                map.insert("type".into(), "agent_start".into());
            }
            AgentEvent::TurnStart { turn } => {
                map.insert("type".into(), "turn_start".into());
                map.insert("turn".into(), (*turn).into());
            }
            AgentEvent::MessageStart { message } => {
                map.insert("type".into(), "message_start".into());
                map.insert(
                    "message".into(),
                    serde_json::to_value(message).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::MessageUpdate { delta } => {
                map.insert("type".into(), "message_update".into());
                map.insert(
                    "delta".into(),
                    serde_json::to_value(delta).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::MessageEnd { message } => {
                map.insert("type".into(), "message_end".into());
                map.insert(
                    "message".into(),
                    serde_json::to_value(message).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                arguments,
            } => {
                map.insert("type".into(), "tool_execution_start".into());
                map.insert("tool_call_id".into(), tool_call_id.clone().into());
                map.insert("tool_name".into(), tool_name.clone().into());
                map.insert("arguments".into(), arguments.clone());
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                update,
            } => {
                map.insert("type".into(), "tool_execution_update".into());
                map.insert("tool_call_id".into(), tool_call_id.clone().into());
                map.insert("tool_name".into(), tool_name.clone().into());
                map.insert("update".into(), update.clone());
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
            } => {
                map.insert("type".into(), "tool_execution_end".into());
                map.insert("tool_call_id".into(), tool_call_id.clone().into());
                map.insert("tool_name".into(), tool_name.clone().into());
                map.insert(
                    "result".into(),
                    serde_json::to_value(result).map_err(serde::ser::Error::custom)?,
                );
                map.insert("is_error".into(), (*is_error).into());
            }
            AgentEvent::RetryStart {
                attempt,
                delay_ms,
                reason,
            } => {
                map.insert("type".into(), "retry_start".into());
                map.insert("attempt".into(), (*attempt).into());
                map.insert("delay_ms".into(), (*delay_ms).into());
                map.insert(
                    "reason".into(),
                    serde_json::to_value(reason).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::RetryEnd { attempt, outcome } => {
                map.insert("type".into(), "retry_end".into());
                map.insert("attempt".into(), (*attempt).into());
                map.insert(
                    "outcome".into(),
                    serde_json::to_value(outcome).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::CompactionStart { trigger } => {
                map.insert("type".into(), "compaction_start".into());
                map.insert(
                    "trigger".into(),
                    serde_json::to_value(trigger).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::CompactionEnd {
                trigger,
                outcome,
                error,
            } => {
                map.insert("type".into(), "compaction_end".into());
                map.insert(
                    "trigger".into(),
                    serde_json::to_value(trigger).map_err(serde::ser::Error::custom)?,
                );
                map.insert(
                    "outcome".into(),
                    serde_json::to_value(outcome).map_err(serde::ser::Error::custom)?,
                );
                if let Some(error) = error {
                    map.insert(
                        "error".into(),
                        serde_json::to_value(error).map_err(serde::ser::Error::custom)?,
                    );
                }
            }
            AgentEvent::TurnEnd { turn } => {
                map.insert("type".into(), "turn_end".into());
                map.insert("turn".into(), (*turn).into());
            }
            AgentEvent::BoundaryEntries { entries } => {
                map.insert("type".into(), "boundary_entries".into());
                map.insert(
                    "entries".into(),
                    serde_json::to_value(entries).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::AgentEnd { reason } => {
                map.insert("type".into(), "agent_end".into());
                map.insert(
                    "reason".into(),
                    serde_json::to_value(reason).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::Error { error } => {
                map.insert("type".into(), "error".into());
                map.insert(
                    "error".into(),
                    serde_json::to_value(error).map_err(serde::ser::Error::custom)?,
                );
            }
            AgentEvent::Custom(value) => {
                map.insert("type".into(), "custom".into());
                // Always wrap the payload so objects containing `type` or
                // `value` cannot collide with the envelope or be mistaken for
                // a scalar during deserialization.
                map.insert("value".into(), value.clone());
            }
        }
        map.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AgentEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let Value::Object(mut map) = value else {
            return Err(serde::de::Error::custom("expected object for AgentEvent"));
        };
        let tag = match map.remove("type") {
            Some(Value::String(tag)) => tag,
            _ => return Err(serde::de::Error::missing_field("type")),
        };
        match tag.as_str() {
            "agent_start" => Ok(AgentEvent::AgentStart),
            "turn_start" => Ok(AgentEvent::TurnStart {
                turn: take_field(&mut map, "turn")?,
            }),
            "message_start" => Ok(AgentEvent::MessageStart {
                message: take_field(&mut map, "message")?,
            }),
            "message_update" => Ok(AgentEvent::MessageUpdate {
                delta: take_field(&mut map, "delta")?,
            }),
            "message_end" => Ok(AgentEvent::MessageEnd {
                message: take_field(&mut map, "message")?,
            }),
            "tool_execution_start" => Ok(AgentEvent::ToolExecutionStart {
                tool_call_id: take_field(&mut map, "tool_call_id")?,
                tool_name: take_field(&mut map, "tool_name")?,
                arguments: take_field(&mut map, "arguments")?,
            }),
            "tool_execution_update" => Ok(AgentEvent::ToolExecutionUpdate {
                tool_call_id: take_field(&mut map, "tool_call_id")?,
                tool_name: take_field(&mut map, "tool_name")?,
                update: take_field(&mut map, "update")?,
            }),
            "tool_execution_end" => Ok(AgentEvent::ToolExecutionEnd {
                tool_call_id: take_field(&mut map, "tool_call_id")?,
                tool_name: take_field(&mut map, "tool_name")?,
                result: take_field(&mut map, "result")?,
                is_error: take_field(&mut map, "is_error")?,
            }),
            "retry_start" => Ok(AgentEvent::RetryStart {
                attempt: take_field(&mut map, "attempt")?,
                delay_ms: take_field(&mut map, "delay_ms")?,
                reason: take_field(&mut map, "reason")?,
            }),
            "retry_end" => Ok(AgentEvent::RetryEnd {
                attempt: take_field(&mut map, "attempt")?,
                outcome: take_field(&mut map, "outcome")?,
            }),
            "compaction_start" => Ok(AgentEvent::CompactionStart {
                trigger: take_field(&mut map, "trigger")?,
            }),
            "compaction_end" => Ok(AgentEvent::CompactionEnd {
                trigger: take_field(&mut map, "trigger")?,
                outcome: take_field(&mut map, "outcome")?,
                error: take_optional_field(&mut map, "error")?,
            }),
            "turn_end" => Ok(AgentEvent::TurnEnd {
                turn: take_field(&mut map, "turn")?,
            }),
            "boundary_entries" => Ok(AgentEvent::BoundaryEntries {
                entries: take_field(&mut map, "entries")?,
            }),
            "agent_end" => Ok(AgentEvent::AgentEnd {
                reason: take_field(&mut map, "reason")?,
            }),
            "error" => Ok(AgentEvent::Error {
                error: take_field(&mut map, "error")?,
            }),
            "custom" => {
                if map.len() == 1 && map.contains_key("value") {
                    Ok(AgentEvent::Custom(
                        map.remove("value").unwrap_or(Value::Null),
                    ))
                } else {
                    // Tolerate the legacy flattened object shape on decode.
                    Ok(AgentEvent::Custom(Value::Object(map)))
                }
            }
            other => Err(serde::de::Error::custom(format!(
                "unknown AgentEvent type: {other}"
            ))),
        }
    }
}
