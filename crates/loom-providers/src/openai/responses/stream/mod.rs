use std::collections::BTreeMap;

use loom_core::{LoomError, ModelEvent};
use serde_json::Value;

mod events;

use crate::shared::stream_transport_error;
use crate::transport::StreamDecoder;
use events::{handle_responses_payload, has_replay_signature, merge_reasoning_signature};

#[derive(Debug, Default)]
struct ResponsesTextState {
    text: String,
    delta_emitted: bool,
    /// Serialized reasoning item for thinking slots, replayed verbatim in
    /// later requests (stateless reasoning continuity).
    signature: Option<String>,
    /// Streamed part text keyed by `summary_index` for reasoning or
    /// `content_index` for message parts. Joined with the provider separator
    /// so streamed and canonical text agree.
    parts: BTreeMap<usize, String>,
}

fn push_text_delta_event(events: &mut Vec<ModelEvent>, index: usize, delta: &str, thinking: bool) {
    if thinking {
        events.push(ModelEvent::ThinkingDelta {
            index,
            delta: delta.to_string(),
        });
    } else {
        events.push(ModelEvent::TextDelta {
            index,
            delta: delta.to_string(),
        });
    }
}

impl ResponsesTextState {
    fn joined_parts(&self, separator: &str) -> String {
        let mut out = String::new();
        let mut first = true;
        for part in self.parts.values() {
            if part.is_empty() {
                continue;
            }
            if !first {
                out.push_str(separator);
            }
            out.push_str(part);
            first = false;
        }
        out
    }

    fn push_part_delta(
        &mut self,
        part: usize,
        delta: &str,
        index: usize,
        events: &mut Vec<ModelEvent>,
        separator: &str,
        thinking: bool,
    ) {
        if delta.is_empty() {
            return;
        }
        let is_new = self.parts.get(&part).is_none_or(|text| text.is_empty());
        let had_content = self.parts.values().any(|text| !text.is_empty());
        if is_new && had_content && !self.text.is_empty() {
            self.text.push_str(separator);
            self.delta_emitted = true;
            push_text_delta_event(events, index, separator, thinking);
        }
        self.parts.entry(part).or_default().push_str(delta);
        self.text.push_str(delta);
        self.delta_emitted = true;
        push_text_delta_event(events, index, delta, thinking);
    }

    fn sync_part(
        &mut self,
        part: usize,
        text: &str,
        index: usize,
        events: &mut Vec<ModelEvent>,
        separator: &str,
        thinking: bool,
    ) {
        if text.is_empty() {
            return;
        }
        self.parts.insert(part, text.to_string());
        let joined = self.joined_parts(separator);
        self.sync_joined(&joined, index, events, thinking);
    }

    fn sync_canonical(
        &mut self,
        canonical: &str,
        index: usize,
        events: &mut Vec<ModelEvent>,
        thinking: bool,
    ) {
        if canonical.is_empty() {
            return;
        }
        self.sync_joined(canonical, index, events, thinking);
    }

    fn sync_joined(
        &mut self,
        joined: &str,
        index: usize,
        events: &mut Vec<ModelEvent>,
        thinking: bool,
    ) {
        if joined.is_empty() || self.text == joined {
            return;
        }
        if let Some(rest) = joined.strip_prefix(self.text.as_str()) {
            if !rest.is_empty() {
                self.text = joined.to_string();
                self.delta_emitted = true;
                push_text_delta_event(events, index, rest, thinking);
            }
        } else {
            // Done events are authoritative: overwrite interim text even when
            // it is not a prefix so the final Message matches canonical text.
            self.text = joined.to_string();
        }
    }
}

#[derive(Debug, Default)]
struct ResponsesToolState {
    call_id: String,
    name: String,
    arguments: String,
    start_emitted: bool,
    args_emitted: bool,
}

#[derive(Debug)]
enum ResponsesSlot {
    Thinking(ResponsesTextState),
    Text(ResponsesTextState),
    Tool(ResponsesToolState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SlotKind {
    Thinking,
    Text,
    Tool,
}

/// Correlation key for streaming Responses items. `output_index` is the
/// primary key; non-compliant servers that omit it fall back to the item id
/// (and only then to a per-kind anonymous slot) instead of colliding on 0.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum OutputKey {
    Index(usize),
    Item(String),
    Anonymous(SlotKind),
}

#[derive(Debug, Default)]
pub(crate) struct ResponsesState {
    /// Content blocks in assigned block-index order. Responses `output_index`
    /// values map to these sequential indices; items without content never
    /// allocate a slot so empty or unknown outputs do not shift later blocks.
    slots: Vec<ResponsesSlot>,
    output_slots: BTreeMap<OutputKey, usize>,
    item_slots: BTreeMap<String, usize>,
    provider: String,
    model: String,
}

impl ResponsesState {
    pub(crate) fn new(provider: String, model: String) -> Self {
        Self {
            provider,
            model,
            ..Default::default()
        }
    }

    fn slot_index(&mut self, key: OutputKey, kind: SlotKind) -> Option<usize> {
        if let Some(&index) = self.output_slots.get(&key) {
            let matches = matches!(
                (&self.slots[index], kind),
                (ResponsesSlot::Thinking(_), SlotKind::Thinking)
                    | (ResponsesSlot::Text(_), SlotKind::Text)
                    | (ResponsesSlot::Tool(_), SlotKind::Tool)
            );
            return matches.then_some(index);
        }
        if matches!(kind, SlotKind::Tool | SlotKind::Text) {
            self.prune_trailing_empty_thinking();
        }
        let index = self.slots.len();
        self.slots.push(match kind {
            SlotKind::Thinking => ResponsesSlot::Thinking(ResponsesTextState::default()),
            SlotKind::Text => ResponsesSlot::Text(ResponsesTextState::default()),
            SlotKind::Tool => ResponsesSlot::Tool(ResponsesToolState::default()),
        });
        let item_id = match &key {
            OutputKey::Item(id) => Some(id.clone()),
            _ => None,
        };
        self.output_slots.insert(key, index);
        if let Some(id) = item_id {
            self.item_slots.insert(id, index);
        }
        Some(index)
    }

    fn push_text_delta(
        &mut self,
        key: OutputKey,
        part: usize,
        delta: &str,
        events: &mut Vec<ModelEvent>,
    ) {
        if delta.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(key, SlotKind::Text) else {
            return;
        };
        let ResponsesSlot::Text(entry) = &mut self.slots[index] else {
            return;
        };
        entry.push_part_delta(part, delta, index, events, "\n", false);
    }

    fn sync_text_part(
        &mut self,
        key: OutputKey,
        part: usize,
        text: &str,
        events: &mut Vec<ModelEvent>,
    ) {
        if text.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(key, SlotKind::Text) else {
            return;
        };
        let ResponsesSlot::Text(entry) = &mut self.slots[index] else {
            return;
        };
        entry.sync_part(part, text, index, events, "\n", false);
    }

    fn sync_text(&mut self, key: OutputKey, text: &str, events: &mut Vec<ModelEvent>) {
        if text.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(key, SlotKind::Text) else {
            return;
        };
        let ResponsesSlot::Text(entry) = &mut self.slots[index] else {
            return;
        };
        entry.sync_canonical(text, index, events, false);
    }

    fn push_thinking_delta(
        &mut self,
        key: OutputKey,
        part: usize,
        delta: &str,
        events: &mut Vec<ModelEvent>,
    ) {
        if delta.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(key, SlotKind::Thinking) else {
            return;
        };
        let ResponsesSlot::Thinking(entry) = &mut self.slots[index] else {
            return;
        };
        entry.push_part_delta(part, delta, index, events, "\n\n", true);
    }

    fn sync_thinking_part(
        &mut self,
        key: OutputKey,
        part: usize,
        text: &str,
        events: &mut Vec<ModelEvent>,
    ) {
        if text.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(key, SlotKind::Thinking) else {
            return;
        };
        let ResponsesSlot::Thinking(entry) = &mut self.slots[index] else {
            return;
        };
        entry.sync_part(part, text, index, events, "\n\n", true);
    }

    fn sync_thinking(&mut self, key: OutputKey, text: &str, events: &mut Vec<ModelEvent>) {
        if text.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(key, SlotKind::Thinking) else {
            return;
        };
        let ResponsesSlot::Thinking(entry) = &mut self.slots[index] else {
            return;
        };
        entry.sync_canonical(text, index, events, true);
    }

    /// Reserve the thinking block slot when a reasoning item starts streaming
    /// so later content keeps its block index even if the summary is empty.
    fn register_thinking(&mut self, key: OutputKey) {
        self.slot_index(key, SlotKind::Thinking);
    }

    /// Store the canonical reasoning item JSON as the thinking block signature
    /// so later requests can replay the item (including encrypted content).
    /// Allocates the thinking slot when the reasoning item was never streamed.
    /// If the slot was pruned before a later text or tool block because its
    /// encrypted content had not arrived yet, re-insert it before later output
    /// indices so canonical block order is preserved.
    fn set_thinking_signature(&mut self, key: OutputKey, item: &Value) {
        if self.output_slots.contains_key(&key) {
            let Some(index) = self.slot_index(key, SlotKind::Thinking) else {
                return;
            };
            let ResponsesSlot::Thinking(entry) = &mut self.slots[index] else {
                return;
            };
            entry.signature = Some(match entry.signature.take() {
                Some(existing) => merge_reasoning_signature(&existing, item),
                None => item.to_string(),
            });
            return;
        }
        let serialized = item.to_string();
        if !has_replay_signature(Some(&serialized)) {
            return;
        }
        let entry = ResponsesTextState {
            signature: Some(serialized),
            ..Default::default()
        };
        self.insert_slot_before_later_indices(key, ResponsesSlot::Thinking(entry));
    }

    fn insert_slot_before_later_indices(&mut self, key: OutputKey, slot: ResponsesSlot) -> usize {
        let insert_at = match &key {
            OutputKey::Index(target) => self
                .output_slots
                .iter()
                .filter_map(|(existing, &slot_idx)| match existing {
                    OutputKey::Index(idx) if idx > target => Some(slot_idx),
                    _ => None,
                })
                .min()
                .unwrap_or(self.slots.len()),
            _ => self.slots.len(),
        };
        if insert_at < self.slots.len() {
            for slot_idx in self.output_slots.values_mut() {
                if *slot_idx >= insert_at {
                    *slot_idx += 1;
                }
            }
            for slot_idx in self.item_slots.values_mut() {
                if *slot_idx >= insert_at {
                    *slot_idx += 1;
                }
            }
        }
        self.slots.insert(insert_at, slot);
        if let OutputKey::Item(id) = &key {
            self.item_slots.insert(id.clone(), insert_at);
        }
        self.output_slots.insert(key, insert_at);
        insert_at
    }

    /// Text and tool deltas emit their block index as soon as the item starts,
    /// while finalize omits an empty unsigned thinking slot. Drop such a slot
    /// before allocating text or tool slots so streamed indices stay aligned
    /// with the terminal message.
    fn prune_trailing_empty_thinking(&mut self) {
        while matches!(
            self.slots.last(),
            Some(ResponsesSlot::Thinking(entry))
                if entry.text.is_empty() && !has_replay_signature(entry.signature.as_deref())
        ) {
            let index = self.slots.len() - 1;
            self.slots.pop();
            self.output_slots.retain(|_, slot| *slot != index);
            self.item_slots.retain(|_, slot| *slot != index);
        }
    }

    fn register_tool(
        &mut self,
        key: OutputKey,
        call_id: &str,
        name: &str,
        events: &mut Vec<ModelEvent>,
    ) {
        if !self.output_slots.contains_key(&key) && call_id.is_empty() && name.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(key, SlotKind::Tool) else {
            return;
        };
        let ResponsesSlot::Tool(entry) = &mut self.slots[index] else {
            return;
        };
        if !call_id.is_empty() {
            entry.call_id = call_id.to_string();
        }
        if !name.is_empty() {
            entry.name = name.to_string();
        }
        if !entry.start_emitted && !entry.call_id.is_empty() && !entry.name.is_empty() {
            entry.start_emitted = true;
            events.push(ModelEvent::ToolCallStart {
                index,
                id: entry.call_id.clone(),
                name: entry.name.clone(),
            });
            // Args that arrived before the call identity was known are
            // buffered; flush them only after ToolCallStart.
            if !entry.args_emitted && !entry.arguments.is_empty() {
                entry.args_emitted = true;
                events.push(ModelEvent::ToolCallArgsDelta {
                    index,
                    delta: entry.arguments.clone(),
                });
            }
        }
    }

    fn push_tool_args(&mut self, key: OutputKey, delta: &str, events: &mut Vec<ModelEvent>) {
        if delta.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(key, SlotKind::Tool) else {
            return;
        };
        let ResponsesSlot::Tool(entry) = &mut self.slots[index] else {
            return;
        };
        entry.arguments.push_str(delta);
        if entry.start_emitted {
            entry.args_emitted = true;
            events.push(ModelEvent::ToolCallArgsDelta {
                index,
                delta: delta.to_string(),
            });
        }
    }

    fn sync_tool_args(&mut self, key: OutputKey, arguments: &str, events: &mut Vec<ModelEvent>) {
        if arguments.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(key, SlotKind::Tool) else {
            return;
        };
        let ResponsesSlot::Tool(entry) = &mut self.slots[index] else {
            return;
        };
        if entry.arguments == arguments {
            return;
        }
        if entry.arguments.is_empty() {
            entry.arguments = arguments.to_string();
            if entry.start_emitted && !entry.args_emitted {
                entry.args_emitted = true;
                events.push(ModelEvent::ToolCallArgsDelta {
                    index,
                    delta: arguments.to_string(),
                });
            }
            return;
        }
        if let Some(rest) = arguments.strip_prefix(entry.arguments.as_str())
            && !rest.is_empty()
        {
            entry.arguments.push_str(rest);
            if entry.start_emitted {
                entry.args_emitted = true;
                events.push(ModelEvent::ToolCallArgsDelta {
                    index,
                    delta: rest.to_string(),
                });
            }
        } else {
            entry.arguments = arguments.to_string();
        }
    }

    fn set_text_silent(&mut self, key: OutputKey, text: &str) {
        if text.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(key, SlotKind::Text) else {
            return;
        };
        let ResponsesSlot::Text(entry) = &mut self.slots[index] else {
            return;
        };
        entry.text = text.to_string();
    }

    fn set_thinking_silent(&mut self, key: OutputKey, text: &str) {
        if text.is_empty() {
            return;
        }
        let Some(index) = self.slot_index(key, SlotKind::Thinking) else {
            return;
        };
        let ResponsesSlot::Thinking(entry) = &mut self.slots[index] else {
            return;
        };
        entry.text = text.to_string();
    }

    fn set_tool_silent(&mut self, key: OutputKey, call_id: &str, name: &str, arguments: &str) {
        if !self.output_slots.contains_key(&key)
            && call_id.is_empty()
            && name.is_empty()
            && arguments.trim().is_empty()
        {
            return;
        }
        let Some(index) = self.slot_index(key, SlotKind::Tool) else {
            return;
        };
        let ResponsesSlot::Tool(entry) = &mut self.slots[index] else {
            return;
        };
        if !call_id.is_empty() {
            entry.call_id = call_id.to_string();
        }
        if !name.is_empty() {
            entry.name = name.to_string();
        }
        // Canonical completed-response arguments are authoritative even when
        // interim streamed deltas were not a prefix of them.
        if !arguments.is_empty() {
            entry.arguments = arguments.to_string();
        }
    }
}

impl StreamDecoder for ResponsesState {
    fn handle_payload(&mut self, payload: &str) -> (Vec<ModelEvent>, bool) {
        handle_responses_payload(payload, self)
    }

    fn missing_termination(&self) -> LoomError {
        stream_transport_error("openai-responses stream ended before response.completed")
    }
}

#[cfg(test)]
mod tests {
    use loom_core::{ContentBlock, ModelEvent};

    use super::ResponsesState;
    use crate::transport::StreamDecoder;

    #[test]
    fn empty_unsigned_reasoning_before_text_keeps_text_index_at_zero() {
        let mut state = ResponsesState::new("openai-responses".into(), "gpt-5".into());
        let mut all_events = Vec::new();
        for payload in [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[]}}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}"#,
            r#"{"type":"response.output_text.delta","output_index":1,"item_id":"msg_1","content_index":0,"delta":"hello"}"#,
            r#"{"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[{"id":"rs_1","type":"reasoning","summary":[]},{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}],"usage":{"input_tokens":5,"output_tokens":2}}}"#,
        ] {
            let (events, _) = state.handle_payload(payload);
            all_events.extend(events);
        }

        let text_delta_indices: Vec<usize> = all_events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::TextDelta { index, .. } => Some(*index),
                _ => None,
            })
            .collect();
        let block_end_indices: Vec<usize> = all_events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::BlockEnd { index } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(text_delta_indices, vec![0], "events: {all_events:?}");
        assert_eq!(block_end_indices, vec![0], "events: {all_events:?}");
        assert!(matches!(
            all_events.last(),
            Some(ModelEvent::Message(msg))
                if msg.content == vec![ContentBlock::Text { text: "hello".into() }]
        ));
    }
}
