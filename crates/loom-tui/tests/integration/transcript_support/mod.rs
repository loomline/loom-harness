#![allow(dead_code)]

use loom_app_client::{
    ArtifactRef, ContentBlock, MediaKind, MediaSource, Message, Role, ToolResult,
};
use loom_protocol::{
    MessageDelta, SessionEvent, SessionInfo, SessionStatus, Snapshot, SnapshotMessage, ToolUpdate,
    TruncatedOutput,
};
use loom_tui::{RenderOptions, Theme, Transcript};
use ratatui::text::Line;
use serde_json::{Value, json};

pub fn snapshot(messages: Vec<Message>) -> Snapshot {
    Snapshot {
        session_id: "session".to_string(),
        log_epoch: 1,
        seq: 1,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: SessionStatus::Idle,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info: SessionInfo::default(),
        messages: messages
            .into_iter()
            .map(|message| SnapshotMessage {
                entry_id: None,
                message,
            })
            .collect(),
        history_cursor: None,
        pending_interactions: Vec::new(),
        pending_ui_prompt_count: 0,
        pending_extension_ui: Vec::new(),
        usage: None,
        extension_states: Vec::new(),
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    }
}

pub fn media(kind: MediaKind, name: Option<&str>) -> ContentBlock {
    ContentBlock::Media {
        kind,
        media_type: "application/octet-stream".to_string(),
        source: MediaSource::Base64 {
            data: "AA==".to_string(),
        },
        name: name.map(str::to_string),
    }
}

pub fn text_block(text: &str) -> ContentBlock {
    ContentBlock::text(text)
}

pub fn thinking_block(text: &str) -> ContentBlock {
    ContentBlock::thinking(text)
}

pub fn tool_call(id: &str, name: &str, arguments: Value) -> ContentBlock {
    ContentBlock::tool_call(id, name, arguments)
}

pub fn tool_result(
    call_id: &str,
    name: Option<&str>,
    content: Vec<ContentBlock>,
    is_error: bool,
) -> ContentBlock {
    ContentBlock::tool_result(call_id, name.map(str::to_string), content, is_error)
}

pub fn truncated_output() -> TruncatedOutput {
    TruncatedOutput {
        total_bytes: 4096,
        artifact_ref: ArtifactRef {
            id: "a1".to_string(),
            location: "blobs/a1".to_string(),
            bytes: 4096,
            sha256: None,
        },
    }
}

pub fn message_start(id: &str, role: Role) -> SessionEvent {
    SessionEvent::MessageStart {
        message_id: id.to_string(),
        role,
        turn_id: "turn-1".to_string(),
    }
}

pub fn message_end(id: &str, message: Message) -> SessionEvent {
    SessionEvent::MessageEnd {
        message_id: id.to_string(),
        message,
        context: None,
    }
}

pub fn text_delta(id: &str, index: usize, delta: &str) -> SessionEvent {
    SessionEvent::MessageDelta {
        message_id: id.to_string(),
        delta: MessageDelta::TextDelta {
            index,
            delta: delta.to_string(),
        },
    }
}

pub fn thinking_delta(id: &str, index: usize, delta: &str) -> SessionEvent {
    SessionEvent::MessageDelta {
        message_id: id.to_string(),
        delta: MessageDelta::ThinkingDelta {
            index,
            delta: delta.to_string(),
        },
    }
}

pub fn tool_start(id: &str, name: &str, arguments: Value) -> SessionEvent {
    SessionEvent::ToolStart {
        tool_call_id: id.to_string(),
        tool_name: name.to_string(),
        arguments,
    }
}

pub fn stdout_update(id: &str, delta: &str) -> SessionEvent {
    SessionEvent::ToolUpdate {
        tool_call_id: id.to_string(),
        tool_name: "bash".to_string(),
        update: ToolUpdate::StdoutDelta {
            delta: delta.to_string(),
        },
    }
}

pub fn stderr_update(id: &str, delta: &str) -> SessionEvent {
    SessionEvent::ToolUpdate {
        tool_call_id: id.to_string(),
        tool_name: "bash".to_string(),
        update: ToolUpdate::StderrDelta {
            delta: delta.to_string(),
        },
    }
}

pub fn tool_end(
    id: &str,
    name: &str,
    result: ToolResult,
    is_error: bool,
    error: Option<loom_app_client::LoomError>,
    duration_ms: Option<u64>,
    truncated: Option<TruncatedOutput>,
) -> SessionEvent {
    SessionEvent::ToolEnd {
        tool_call_id: id.to_string(),
        tool_name: name.to_string(),
        result,
        is_error,
        error,
        duration_ms,
        truncated,
    }
}

pub fn bash_args(command: &str) -> Value {
    json!({ "command": command })
}

pub fn render_all(transcript: &mut Transcript, width: usize) -> Vec<Line<'static>> {
    render_all_with(transcript, width, &Theme::dark(), RenderOptions::default())
}

pub fn render_all_with(
    transcript: &mut Transcript,
    width: usize,
    theme: &Theme,
    options: RenderOptions,
) -> Vec<Line<'static>> {
    transcript.render_visible(width, 10_000, theme, options)
}
