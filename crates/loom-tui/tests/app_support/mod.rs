#![allow(dead_code)]

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    ActiveTurn, AttachmentRef, ClientError, CommandInfo, CommandKind, CommandOutputAction,
    ContextUsage, InteractionKind, LoomError, ModelSummary, PendingInteraction, RpcError,
    SessionEvent, SessionEventParams, SessionInfo, SessionListEntry, SessionPlanState,
    SessionStatus, SessionUsageSummary, Snapshot, SnapshotMessage,
};
use loom_core::{ArtifactRef, Message};
pub use loom_tui::Effect;
use loom_tui::{
    AppState, GenericToolRenderer, KeyStroke, TermInput, Theme, ToolRenderer, ToolRendererRegistry,
    ToolView,
};
use ratatui::text::Line;
use std::sync::Arc;

pub const SESSION: &str = "session-1";

pub fn user_message(text: &str) -> Message {
    Message::user(text)
}

pub fn assistant_message(text: &str) -> Message {
    Message::assistant_text(text)
}

pub fn snapshot_with(messages: Vec<SnapshotMessage>) -> Snapshot {
    Snapshot {
        session_id: SESSION.to_string(),
        log_epoch: 1,
        seq: 10,
        status: SessionStatus::Idle,
        active_turn: None,
        info: {
            let mut info = SessionInfo::default();
            info.name = Some("demo".to_string());
            info.model = Some("claude-sonnet".to_string());
            info.permission_mode = Some("default".to_string());
            info.thinking_level = Some("off".to_string());
            info.plan = Some(SessionPlanState {
                active: false,
                contents: None,
            });
            info.context = Some(ContextUsage {
                prompt_tokens: 100,
                context_window: 1000,
            });
            info
        },
        messages,
        history_cursor: None,
        pending_interactions: Vec::new(),
        usage: Some(SessionUsageSummary {
            input_tokens: 120,
            output_tokens: 30,
            cache_read_input_tokens: 40,
            cache_creation_input_tokens: 5,
            cost_usd: Some(0.0123),
        }),
        extension_states: Vec::new(),
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
    }
}

pub fn snapshot() -> Snapshot {
    snapshot_with(Vec::new())
}

pub fn entry(id: &str, message: Message) -> SnapshotMessage {
    SnapshotMessage {
        entry_id: Some(id.to_string()),
        message,
    }
}

pub fn new_state() -> AppState {
    AppState::from_snapshot(&snapshot()).with_workspace("/work")
}

pub fn state_with(snapshot: &Snapshot) -> AppState {
    AppState::from_snapshot(snapshot).with_workspace("/work")
}

pub struct TestSubagentRenderer;

impl ToolRenderer for TestSubagentRenderer {
    fn render_header(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        GenericToolRenderer.render_header(name, arguments, theme, width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        GenericToolRenderer.render_output(view, expanded, theme, width)
    }

    fn subagent_session_id(&self, _tool_name: &str, output: &str) -> Option<String> {
        output.lines().rev().find_map(|line| {
            line.trim()
                .strip_prefix("subagent session:")
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        })
    }
}

pub fn subagent_renderers() -> ToolRendererRegistry {
    let mut registry = ToolRendererRegistry::new();
    registry.register("delegating", Arc::new(TestSubagentRenderer));
    registry.register_namespace("worker", Arc::new(TestSubagentRenderer));
    registry
}

pub fn state_with_subagent_renderers(snapshot: &Snapshot) -> AppState {
    let mut state = state_with(snapshot);
    state.set_tool_renderers(subagent_renderers());
    state
}

pub fn key(code: KeyCode) -> KeyStroke {
    KeyStroke::new(code, KeyModifiers::NONE)
}

pub fn ch(ch: char) -> KeyStroke {
    KeyStroke::char(ch)
}

pub fn ctrl(ch: char) -> KeyStroke {
    KeyStroke::ctrl(ch)
}

pub fn alt_enter() -> KeyStroke {
    KeyStroke::new(KeyCode::Enter, KeyModifiers::ALT)
}

pub fn press(state: &mut AppState, stroke: KeyStroke) -> Vec<Effect> {
    state.handle_term(TermInput::Key(stroke))
}

pub fn type_text(state: &mut AppState, text: &str) {
    for c in text.chars() {
        press(state, ch(c));
    }
}

pub fn submit_text(state: &mut AppState, text: &str) -> Vec<Effect> {
    type_text(state, text);
    press(state, key(KeyCode::Enter))
}

/// Type a slash command line and submit it without palette completion.
pub fn run_slash(state: &mut AppState, line: &str) -> Vec<Effect> {
    type_text(state, line);
    if state.palette.is_active() && !state.palette.matches().is_empty() {
        press(state, key(KeyCode::Esc));
    }
    press(state, key(KeyCode::Enter))
}

pub fn paste(state: &mut AppState, text: &str) -> Vec<Effect> {
    state.handle_term(TermInput::Paste(text.to_string()))
}

pub fn event(seq: u64, event: SessionEvent) -> SessionEventParams {
    SessionEventParams {
        session_id: SESSION.to_string(),
        log_epoch: 1,
        seq,
        event_id: format!("evt-{seq}"),
        timestamp: 1_700_000_000_000 + seq,
        event,
    }
}

pub fn foreign_event(seq: u64, ev: SessionEvent) -> SessionEventParams {
    let mut params = event(seq, ev);
    params.session_id = "other-session".to_string();
    params
}

pub fn render(state: &mut AppState) -> String {
    let width = state.viewport_width;
    let height = 500;
    let lines =
        state
            .transcript
            .render_visible(width, height, &Theme::dark(), state.render_options());
    lines_to_text(&lines)
}

pub fn lines_to_text(lines: &[Line<'static>]) -> String {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn rpc_error() -> ClientError {
    ClientError::Rpc(RpcError::new(-32000, "boom"))
}

pub fn transport_error() -> ClientError {
    ClientError::Transport("closed".to_string())
}

pub fn model(id: &str, provider: &str) -> ModelSummary {
    ModelSummary {
        id: id.to_string(),
        provider: provider.to_string(),
        context_window: 200_000,
        max_output_tokens: 8_192,
    }
}

pub fn models() -> Vec<ModelSummary> {
    vec![
        model("claude-sonnet", "anthropic"),
        model("claude-opus", "anthropic"),
        model("gpt-4o", "openai"),
    ]
}

pub fn command(name: &str, description: &str, kind: CommandKind) -> CommandInfo {
    CommandInfo {
        name: name.to_string(),
        description: description.to_string(),
        kind,
        source: None,
        argument_hint: None,
        output_action: match kind {
            CommandKind::Skill | CommandKind::Template => CommandOutputAction::SubmitToModel,
            _ => CommandOutputAction::Display,
        },
        hidden: false,
        overrides_local: false,
    }
}

pub fn session_entry(session_id: &str, name: Option<&str>) -> SessionListEntry {
    SessionListEntry {
        session_id: session_id.to_string(),
        name: name.map(str::to_string),
        leaf: None,
        entry_count: 2,
        message_count: 1,
        updated_at: None,
        model: None,
        parent_session_id: None,
    }
}

pub fn approval(id: &str) -> PendingInteraction {
    PendingInteraction::new(
        id,
        InteractionKind::ToolApproval {
            call_id: "call-1".to_string(),
            tool_name: "bash".to_string(),
            arguments: serde_json::json!({"command": "ls"}),
            reason: None,
            annotations: Default::default(),
        },
    )
}

pub fn user_input(id: &str, prompt: &str) -> PendingInteraction {
    PendingInteraction::user_input(id, prompt)
}

pub fn attachment_ref() -> AttachmentRef {
    AttachmentRef {
        artifact_ref: ArtifactRef {
            id: "blob-1".to_string(),
            location: "blobs/blob-1".to_string(),
            bytes: 12,
            sha256: None,
        },
        name: "note.txt".to_string(),
        media_type: "text/plain".to_string(),
        bytes: 12,
        sha256: "abc".to_string(),
        kind: loom_core::MediaKind::File,
    }
}

pub fn turn(index: usize) -> ActiveTurn {
    ActiveTurn {
        turn_id: format!("turn-{index}"),
        index,
    }
}

pub fn error_message(message: &str) -> LoomError {
    LoomError::provider(message)
}
