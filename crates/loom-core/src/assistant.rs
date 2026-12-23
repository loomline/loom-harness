//! Partial assistant message assembly for streamed model responses.
//!
//! Providers stream deltas; if a run is cancelled or errors mid-stream the
//! transcript and event stream still need a terminal assistant message so
//! consumers never observe an unclosed `MessageStart`. The assembler keeps the
//! best-effort content produced so far and finalizes it with an abort or error
//! stop reason.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::event::MessageDelta;
use crate::message::{ContentBlock, Message, StopReason, Usage};
use crate::streaming_json::parse_partial_json;

#[derive(Default)]
pub(crate) struct PartialAssistant {
    /// Sparse by provider block index: a malformed or hostile index must not
    /// allocate proportional to its value, and final content stays ordered.
    blocks: BTreeMap<usize, PartialBlock>,
    provider: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
}

#[derive(Debug, Clone)]
enum PartialBlock {
    Text(String),
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        args: String,
        /// Set when the block came from a complete terminal message so the
        /// structured arguments survive without a lossy string round-trip.
        fixed: Option<Value>,
        arguments_error: Option<String>,
    },
    /// Blocks that have no streaming delta form (media, hints, custom, ...).
    Raw(ContentBlock),
}

impl PartialAssistant {
    pub(crate) fn from_message(message: &Message) -> Self {
        let mut partial = Self {
            provider: message.provider.clone(),
            model: message.model.clone(),
            usage: message.usage,
            ..Self::default()
        };
        for (index, block) in message.content.iter().enumerate() {
            let partial_block = match block {
                ContentBlock::Text { text } => PartialBlock::Text(text.clone()),
                ContentBlock::Thinking {
                    thinking,
                    signature,
                } => PartialBlock::Thinking {
                    thinking: thinking.clone(),
                    signature: signature.clone(),
                },
                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    arguments_error,
                } => PartialBlock::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    args: String::new(),
                    fixed: Some(arguments.clone()),
                    arguments_error: arguments_error.clone(),
                },
                other => PartialBlock::Raw(other.clone()),
            };
            partial.blocks.insert(index, partial_block);
        }
        partial
    }

    pub(crate) fn apply(&mut self, delta: &MessageDelta) {
        match delta {
            MessageDelta::TextDelta { index, delta } => {
                match self
                    .blocks
                    .entry(*index)
                    .or_insert_with(|| PartialBlock::Text(String::new()))
                {
                    PartialBlock::Text(text) => text.push_str(delta),
                    block => *block = PartialBlock::Text(delta.clone()),
                }
            }
            MessageDelta::ThinkingDelta { index, delta } => {
                match self
                    .blocks
                    .entry(*index)
                    .or_insert_with(|| PartialBlock::Thinking {
                        thinking: String::new(),
                        signature: None,
                    }) {
                    PartialBlock::Thinking { thinking, .. } => thinking.push_str(delta),
                    block => {
                        *block = PartialBlock::Thinking {
                            thinking: delta.clone(),
                            signature: None,
                        }
                    }
                }
            }
            MessageDelta::SignatureDelta { index, delta } => {
                match self
                    .blocks
                    .entry(*index)
                    .or_insert_with(|| PartialBlock::Thinking {
                        thinking: String::new(),
                        signature: Some(String::new()),
                    }) {
                    PartialBlock::Thinking { signature, .. } => {
                        signature.get_or_insert_with(String::new).push_str(delta);
                    }
                    block => {
                        *block = PartialBlock::Thinking {
                            thinking: String::new(),
                            signature: Some(delta.clone()),
                        }
                    }
                }
            }
            MessageDelta::ToolCallStart { index, id, name } => {
                self.blocks.insert(
                    *index,
                    PartialBlock::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        args: String::new(),
                        fixed: None,
                        arguments_error: None,
                    },
                );
            }
            MessageDelta::ToolCallArgsDelta { index, delta } => {
                match self
                    .blocks
                    .entry(*index)
                    .or_insert_with(|| PartialBlock::ToolCall {
                        id: String::new(),
                        name: String::new(),
                        args: String::new(),
                        fixed: None,
                        arguments_error: None,
                    }) {
                    PartialBlock::ToolCall {
                        args,
                        fixed,
                        arguments_error,
                        ..
                    } => {
                        if let Some(value) = fixed.take() {
                            args.push_str(&value.to_string());
                        }
                        *arguments_error = None;
                        args.push_str(delta);
                    }
                    block => {
                        *block = PartialBlock::ToolCall {
                            id: String::new(),
                            name: String::new(),
                            args: delta.clone(),
                            fixed: None,
                            arguments_error: None,
                        }
                    }
                }
            }
            MessageDelta::BlockEnd { .. } => {}
        }
    }

    pub(crate) fn finish(self, stop_reason: StopReason) -> Message {
        let PartialAssistant {
            blocks,
            provider,
            model,
            usage,
        } = self;
        let content = blocks
            .into_values()
            .filter_map(|block| match block {
                PartialBlock::Text(text) => Some(ContentBlock::Text { text }),
                PartialBlock::Thinking {
                    thinking,
                    signature,
                } => Some(ContentBlock::Thinking {
                    thinking,
                    signature,
                }),
                PartialBlock::ToolCall {
                    id,
                    name,
                    args,
                    fixed,
                    arguments_error,
                } => {
                    if id.trim().is_empty() || name.trim().is_empty() {
                        return None;
                    }
                    Some(ContentBlock::ToolCall {
                        id,
                        name,
                        arguments: fixed.unwrap_or_else(|| partial_arguments(&args)),
                        arguments_error,
                    })
                }
                PartialBlock::Raw(block) => Some(block),
            })
            .collect();
        let mut message = Message::assistant(content);
        message.stop_reason = Some(stop_reason);
        message.provider = provider;
        message.model = model;
        message.usage = usage;
        message
    }
}

fn partial_arguments(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Default::default());
    }
    parse_partial_json(raw).unwrap_or_else(|| Value::String(raw.to_string()))
}
