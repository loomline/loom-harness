#![allow(dead_code)]

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    ActiveTurn, AttachmentRef, ClientError, CommandAction, CommandActionKind, CommandInfo,
    CommandKind, CommandOutputAction, ContextUsage, InteractionKind, LoomError, ModelSummary,
    PendingInteraction, RpcError, ServerCapabilities, SessionEvent, SessionEventParams,
    SessionInfo, SessionListEntry, SessionStatus, SessionUsageSummary, Snapshot, SnapshotMessage,
    UiDescriptor, UiSlot,
};
use loom_app_client::{ArtifactRef, ContentBlock, Message, Role};
pub use loom_tui::Effect;
use loom_tui::{
    AppState, GenericToolRenderer, KeyStroke, TermInput, Theme, ToolRenderer, ToolRendererRegistry,
    ToolView, TranscriptItem, TranscriptItemRenderer, TranscriptItemRendererRegistry,
};
use ratatui::text::Line;
use std::sync::Arc;

pub const SESSION: &str = "session-1";

/// Server capabilities advertising every built-in protocol method plus
/// steering and approval recording to match default `loom-app-server`.
pub fn test_capabilities() -> ServerCapabilities {
    ServerCapabilities {
        attachments: true,
        media: vec![
            loom_app_client::MediaKind::Image,
            loom_app_client::MediaKind::File,
        ],
        methods: loom_app_client::methods::ALL
            .iter()
            .map(|method| method.to_string())
            .collect(),
        steering: vec!["steer".to_string(), "follow_up".to_string()],
        approval_recorder: true,
        ..ServerCapabilities::default()
    }
}

fn host_footer_descriptor(id: &str, text: &str) -> UiDescriptor {
    UiDescriptor {
        extension: "host".to_string(),
        id: id.to_string(),
        slot: UiSlot::Footer,
        text: text.to_string(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: Vec::new(),
    }
}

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
        info: {
            let mut info = SessionInfo::default();
            info.name = Some("demo".to_string());
            info.model = Some("claude-sonnet".to_string());
            info.permission_mode = Some("default".to_string());
            info.thinking_level = Some("off".to_string());
            info.context = Some(ContextUsage {
                prompt_tokens: 100,
                context_window: 1000,
                ..Default::default()
            });
            info
        },
        messages,
        history_cursor: None,
        pending_interactions: Vec::new(),
        pending_ui_prompt_count: 0,
        pending_extension_ui: Vec::new(),
        usage: Some(SessionUsageSummary {
            input_tokens: 120,
            output_tokens: 30,
            cache_read_input_tokens: 40,
            cache_creation_input_tokens: 5,
            reasoning_tokens: None,
            cost_usd: Some(0.0123),
        }),
        extension_states: Vec::new(),
        ui_descriptors: {
            let mut descriptors = vec![
                host_footer_descriptor("model", "claude-sonnet"),
                host_footer_descriptor("permission", "default"),
            ];
            if let Some(level) = info_view_placeholder() {
                descriptors.push(host_footer_descriptor("thinking", &level));
            }
            descriptors
        },
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    }
}

fn info_view_placeholder() -> Option<String> {
    Some("thinking: off".to_string())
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
    state_with(&snapshot())
}

/// Test-side host classifier mirroring the coding agent's notification frames.
struct TestNotificationRenderer;

impl TranscriptItemRenderer for TestNotificationRenderer {
    fn classify(&self, message: &Message) -> Option<TranscriptItem> {
        if message.role != Role::User {
            return None;
        }
        let text = message.content.iter().find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })?;
        let rest = text.strip_prefix("[subagent notification: ")?;
        let (header, after) = match rest.split_once('\n') {
            Some((header, after)) => (header, Some(after)),
            None => (rest, None),
        };
        let kind = header.strip_suffix(']').unwrap_or(header).trim();
        let after = after.unwrap_or("");
        let mut cursor = after;
        let mut child = None;
        let mut definition = None;
        if let Some((line, rest)) = cursor.split_once('\n')
            && let Some(value) = line.strip_prefix("child: ")
        {
            child = Some(value.trim().to_string());
            cursor = rest;
        }
        if let Some((line, rest)) = cursor.split_once('\n')
            && let Some(value) = line.strip_prefix("definition: ")
        {
            definition = Some(value.trim().to_string());
            cursor = rest;
        }
        let body = cursor.strip_prefix('\n').unwrap_or(cursor);
        let mut meta = Vec::new();
        if let Some(child) = &child {
            meta.push(format!("child: {child}"));
        }
        if let Some(definition) = &definition {
            meta.push(format!("definition: {definition}"));
        }
        Some(TranscriptItem {
            custom_type: "notification".to_string(),
            header: format!("subagent notification: {kind}"),
            meta,
            text: body.to_string(),
            child_session_id: child,
        })
    }
}

pub fn test_item_renderers() -> TranscriptItemRendererRegistry {
    TranscriptItemRendererRegistry::new().with_renderer(Arc::new(TestNotificationRenderer))
}

pub fn state_with(snapshot: &Snapshot) -> AppState {
    let mut state = AppState::from_snapshot_with_renderers(
        snapshot,
        ToolRendererRegistry::new(),
        test_item_renderers(),
    )
    .with_workspace("/work");
    state.set_capabilities(test_capabilities());
    state.set_commands(domain_commands());
    state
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

    fn child_session_id(&self, _tool_name: &str, output: &str) -> Option<String> {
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
        execution: None,
        frame: None,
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
        api: None,
        context_window: 200_000,
        max_output_tokens: 8_192,
        capabilities: None,
        pricing: None,
        base_url_override: None,
        context_window_overridden: None,
    }
}

pub fn models() -> Vec<ModelSummary> {
    vec![
        model("claude-sonnet", "anthropic"),
        model("claude-opus", "anthropic"),
        model("gpt-4o", "openai"),
    ]
}

pub fn action_command(
    name: &str,
    description: &str,
    action: CommandAction,
    hint: Option<&str>,
) -> CommandInfo {
    CommandInfo {
        name: name.to_string(),
        description: description.to_string(),
        kind: CommandKind::Extension,
        source: Some("builtin".to_string()),
        argument_hint: hint.map(str::to_string),
        output_action: CommandOutputAction::Display,
        action: Some(action),
        hidden: false,
        overrides_local: true,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    }
}

/// Coding-agent-style server command descriptors with generic UI actions.
pub fn domain_commands() -> Vec<CommandInfo> {
    vec![
        action_command(
            "model",
            "Show or switch the model",
            CommandAction::new(CommandActionKind::PickModel),
            Some("[id]"),
        ),
        action_command(
            "new",
            "Start a new session",
            CommandAction::new(CommandActionKind::NewSession),
            None,
        ),
        action_command(
            "sessions",
            "List, resume, rename, or delete sessions",
            CommandAction::new(CommandActionKind::PickSession),
            None,
        ),
        action_command(
            "rename",
            "Rename the current session",
            CommandAction::new(CommandActionKind::RenameSession),
            Some("<name>"),
        ),
        action_command(
            "fork",
            "Fork the session at an entry",
            CommandAction::new(CommandActionKind::PickFork),
            Some("[entry-id]"),
        ),
        action_command(
            "tree",
            "Browse the session tree and switch branches",
            CommandAction::new(CommandActionKind::PickTree),
            None,
        ),
        action_command(
            "compact",
            "Compact the conversation context",
            CommandAction::new(CommandActionKind::Compact),
            None,
        ),
        action_command(
            "thinking",
            "Show or set the thinking level",
            CommandAction::with_options(
                CommandActionKind::PickThinking,
                ["off", "low", "medium", "high"],
            ),
            Some("[level]"),
        ),
        action_command(
            "cost",
            "Show token usage and estimated cost",
            CommandAction::new(CommandActionKind::ShowUsage),
            None,
        ),
        action_command(
            "attach",
            "Attach a file path to the next prompt",
            CommandAction::new(CommandActionKind::Attach),
            Some("<path>"),
        ),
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
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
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
        last_user_message: None,
        status: None,
        resumable: false,
        relationship: None,
        subsession: None,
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
        kind: loom_app_client::MediaKind::File,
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
