//! Maps loom app-server session events onto ACP session updates.

use std::collections::HashMap;

use loom_app_client::{
    AppClient, InteractionResolveParams, MessageDelta, SessionEvent, ToolUpdate, UiDocument, UiNode,
};
use loom_core::{
    AgentEndReason, ApprovalReason, ContentBlock as CoreContentBlock, FailureRecord,
    InteractionKind, InteractionResolution, Role, StopReason, ToolResult,
};
use serde_json::json;

use crate::backend::AcpEventSink;
use crate::mapper_errors::{
    format_failure_record_message, sanitize_failure_record, sanitize_tool_failure,
};
use crate::protocol::{
    AcpEvent, AcpStopReason, PermissionToolCall, RequestPermissionParams, SessionUpdate,
    ToolCallContent, ToolCallStatus, ToolKind,
};

#[derive(Default)]
struct StreamFlags {
    text: bool,
    thinking: bool,
}

/// Stateful per-prompt translator from app-server events to ACP updates and
/// stop reasons.
pub(crate) struct EventMapper {
    target_turn: Option<String>,
    seen_target_turn: bool,
    turn_end_stop: Option<AcpStopReason>,
    streams: HashMap<String, StreamFlags>,
    client: Option<AppClient>,
    allow_always: bool,
    last_emitted_error: Option<FailureRecord>,
}

impl EventMapper {
    pub(crate) fn new(target_turn: Option<String>, client: Option<AppClient>) -> Self {
        Self {
            target_turn,
            seen_target_turn: false,
            turn_end_stop: None,
            streams: HashMap::new(),
            client,
            // Fail closed: keep `allow_always` out of options unless the
            // backend explicitly reports remembered-approval support.
            allow_always: false,
            last_emitted_error: None,
        }
    }

    pub(crate) fn with_always_allow(mut self, allow_always: bool) -> Self {
        self.allow_always = allow_always;
        self
    }

    /// Marks the target turn as active after an authoritative snapshot showed
    /// it running, so its later terminal `AgentEnd` is not ignored as stale.
    pub(crate) fn mark_target_turn_seen(&mut self) {
        if self.target_turn.is_some() {
            self.seen_target_turn = true;
        }
    }

    /// Stop reason used when a resync snapshot shows no active target turn and
    /// no terminal event can arrive anymore.
    pub(crate) fn stop_from_snapshot(&mut self) -> AcpStopReason {
        self.turn_end_stop.take().unwrap_or(AcpStopReason::EndTurn)
    }

    /// Surfaces a sanitized `SessionInfo.last_error` as an ACP session update,
    /// suppressing `AuditOnly` records and consecutive duplicates. Returns
    /// `true` when a visible error record was present.
    pub(crate) fn map_session_last_error(
        &mut self,
        last_error: Option<&FailureRecord>,
        events: &AcpEventSink,
    ) -> bool {
        let Some(sanitized) = last_error.and_then(sanitize_failure_record) else {
            if last_error.is_none() {
                self.last_emitted_error = None;
            }
            return false;
        };
        if self.last_emitted_error.as_ref() != Some(&sanitized) {
            emit(
                events,
                SessionUpdate::message_chunk(format_failure_record_message(&sanitized)),
            );
            self.last_emitted_error = Some(sanitized);
        }
        true
    }

    /// Maps a protocol extension UI document to a plain-text fallback update.
    /// ACP has no interactive extension UI surface; the caller resolves the
    /// pending UI request as cancelled so the extension waiter never hangs.
    pub(crate) fn map_extension_ui(
        &mut self,
        extension: &str,
        document: &UiDocument,
        events: &AcpEventSink,
    ) {
        let body = ui_document_text(document);
        if body.is_empty() {
            return;
        }
        let prefix = if extension.is_empty() {
            "extension ui".to_string()
        } else {
            format!("extension ui ({extension})")
        };
        emit(
            events,
            SessionUpdate::message_chunk(format!("{prefix}: {body}")),
        );
    }

    /// Maps a forwarded child `InteractionPending` event onto an ACP
    /// permission request carrying child session context, without disturbing
    /// the parent turn cursor or state.
    pub(crate) fn map_child_interaction_pending(
        &mut self,
        child_session_id: &str,
        mut interaction: loom_core::PendingInteraction,
        events: &AcpEventSink,
    ) {
        if interaction.session_id.is_none() {
            interaction.session_id = Some(child_session_id.to_string());
        }
        match interaction.kind {
            InteractionKind::ToolApproval {
                call_id,
                tool_name,
                arguments,
                reason,
                ..
            } => {
                let base_title = format_permission_title(
                    &tool_name,
                    reason.as_deref(),
                    interaction.reason.as_ref(),
                    &interaction.suggestions,
                );
                let title = format!("[child {child_session_id}] {base_title}");
                events(AcpEvent::PermissionRequest {
                    interaction_id: interaction.id,
                    tool_call: PermissionToolCall::new(call_id, title, Some(arguments)),
                    // Narrowed child approvals never offer `allow_always` or
                    // persistent rule-amendment suggestions over ACP.
                    options: RequestPermissionParams::options_with_suggestions(false, &[]),
                });
            }
            InteractionKind::UserInput { .. } => {
                // Delegate fail-closed denial so the child waiter never hangs.
                let _ = self.map_event(SessionEvent::InteractionPending { interaction }, events);
            }
        }
    }

    /// Applies one session event and returns the stop reason when the target
    /// turn reaches its terminal `AgentEnd`.
    pub(crate) fn map_event(
        &mut self,
        event: SessionEvent,
        events: &AcpEventSink,
    ) -> Option<AcpStopReason> {
        match event {
            SessionEvent::TurnStart { turn_id, .. } => {
                if self.turn_is_target(&turn_id) {
                    self.seen_target_turn = true;
                }
                None
            }
            SessionEvent::TurnEnd {
                turn_id,
                stop_reason,
                reason,
                ..
            } => {
                if self.turn_is_target(&turn_id) {
                    if self.target_turn.as_deref() == Some(turn_id.as_str()) {
                        self.seen_target_turn = true;
                    }
                    if let Some(stop) = reason.as_ref().and_then(agent_end_reason_stop) {
                        self.turn_end_stop = Some(stop);
                    } else if let Some(stop) = stop_reason.as_ref().and_then(stop_reason_to_acp) {
                        self.turn_end_stop = Some(stop);
                    }
                }
                None
            }
            SessionEvent::AgentEnd { reason } => {
                if self.target_turn.is_some() && !self.seen_target_turn {
                    return None;
                }
                let stop = match reason {
                    AgentEndReason::Cancelled => AcpStopReason::Cancelled,
                    AgentEndReason::Error => AcpStopReason::Refusal,
                    AgentEndReason::Completed
                    | AgentEndReason::MaxTurns
                    | AgentEndReason::Suspended => {
                        self.turn_end_stop.unwrap_or(AcpStopReason::EndTurn)
                    }
                };
                Some(stop)
            }
            SessionEvent::MessageStart {
                message_id, role, ..
            } => {
                if role == Role::Assistant {
                    self.streams.entry(message_id).or_default();
                }
                None
            }
            SessionEvent::MessageDelta { message_id, delta } => {
                match delta {
                    MessageDelta::TextDelta { delta, .. } if !delta.is_empty() => {
                        self.streams.entry(message_id).or_default().text = true;
                        emit(events, SessionUpdate::message_chunk(delta));
                    }
                    MessageDelta::ThinkingDelta { delta, .. } if !delta.is_empty() => {
                        self.streams.entry(message_id).or_default().thinking = true;
                        emit(events, SessionUpdate::thought_chunk(delta));
                    }
                    _ => {}
                }
                None
            }
            SessionEvent::MessageEnd {
                message_id,
                message,
                ..
            } => {
                let flags = self.streams.remove(&message_id).unwrap_or_default();
                if message.role == Role::Assistant {
                    if !flags.thinking {
                        for block in &message.content {
                            if let CoreContentBlock::Thinking { thinking, .. } = block
                                && !thinking.is_empty()
                            {
                                emit(events, SessionUpdate::thought_chunk(thinking.clone()));
                            }
                        }
                    }
                    if !flags.text {
                        for block in &message.content {
                            if let CoreContentBlock::Text { text } = block
                                && !text.is_empty()
                            {
                                emit(events, SessionUpdate::message_chunk(text.clone()));
                            }
                        }
                    }
                }
                None
            }
            SessionEvent::ToolStart {
                tool_call_id,
                tool_name,
                arguments,
            } => {
                emit(
                    events,
                    SessionUpdate::tool_call(tool_call_id, tool_name, Some(arguments)),
                );
                None
            }
            SessionEvent::ToolUpdate {
                tool_call_id,
                update,
                ..
            } => {
                let text = match update {
                    ToolUpdate::StdoutDelta { delta } => delta,
                    ToolUpdate::StderrDelta { delta } => delta,
                    ToolUpdate::Progress { data } => format!("progress: {data}"),
                    _ => String::new(),
                };
                if !text.is_empty() {
                    emit(
                        events,
                        SessionUpdate::tool_call_update(
                            tool_call_id,
                            ToolCallStatus::InProgress,
                            Some(vec![ToolCallContent::text(text)]),
                            None,
                        ),
                    );
                }
                None
            }
            SessionEvent::ToolEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
                error,
                truncated,
                ..
            } => {
                let ToolResult {
                    content: blocks,
                    synthetic,
                    failure,
                    structured_output,
                    ..
                } = result;
                let sanitized_failure = failure.as_ref().map(sanitize_tool_failure);
                let mut content = Vec::new();
                render_authored_blocks(&blocks, &mut content);
                if content.is_empty() {
                    if let Some(error) = &error {
                        content.push(ToolCallContent::text(error.message.clone()));
                    } else if is_error {
                        content.push(ToolCallContent::text("tool failed"));
                    }
                }
                let update = SessionUpdate::ToolCallUpdate {
                    tool_call_id,
                    status: Some(if is_error {
                        ToolCallStatus::Failed
                    } else {
                        ToolCallStatus::Completed
                    }),
                    title: Some(tool_name),
                    kind: Some(ToolKind::Other),
                    content: (!content.is_empty()).then_some(content),
                    raw_input: None,
                    raw_output: Some(json!({
                        "isError": is_error,
                        "synthetic": synthetic,
                        "error": error,
                        "failure": sanitized_failure,
                        "truncated": truncated,
                        "structuredOutput": structured_output,
                    })),
                };
                emit(events, update);
                None
            }
            SessionEvent::InteractionPending { interaction } => {
                match interaction.kind {
                    InteractionKind::ToolApproval {
                        call_id,
                        tool_name,
                        arguments,
                        reason,
                        ..
                    } => {
                        let title = format_permission_title(
                            &tool_name,
                            reason.as_deref(),
                            interaction.reason.as_ref(),
                            &interaction.suggestions,
                        );
                        events(AcpEvent::PermissionRequest {
                            interaction_id: interaction.id,
                            tool_call: PermissionToolCall::new(call_id, title, Some(arguments)),
                            options: RequestPermissionParams::options_with_suggestions(
                                self.allow_always,
                                &interaction.suggestions,
                            ),
                        });
                    }
                    InteractionKind::UserInput { .. } => {
                        // ACP permission requests cannot carry free-form input;
                        // deny fail-closed when authoritative correlation is present.
                        if let (
                            Some(client),
                            Some(session_id),
                            Some(invocation_id),
                            Some(operation_id),
                            Some(attempt),
                            Some(argument_digest),
                        ) = (
                            self.client.clone(),
                            interaction.session_id.filter(|v| !v.trim().is_empty()),
                            interaction.invocation_id.filter(|v| !v.trim().is_empty()),
                            interaction.operation_id.filter(|v| !v.trim().is_empty()),
                            interaction.attempt,
                            interaction.argument_digest.filter(|v| !v.trim().is_empty()),
                        ) {
                            let params = InteractionResolveParams {
                                session_id,
                                interaction_id: interaction.id,
                                resolution: InteractionResolution::denied(Some(
                                    "interactive user input is not supported over ACP".to_string(),
                                )),
                                invocation_id,
                                operation_id,
                                attempt,
                                argument_digest,
                            };
                            tokio::spawn(async move {
                                let _ = client.interaction_resolve_params(params).await;
                            });
                        }
                    }
                }
                None
            }
            SessionEvent::StateChanged { info } => {
                self.map_session_last_error(info.last_error.as_ref(), events);
                None
            }
            SessionEvent::Error { error, turn_id } => {
                if turn_id
                    .as_deref()
                    .is_none_or(|turn_id| self.turn_is_target(turn_id))
                {
                    emit(
                        events,
                        SessionUpdate::message_chunk(format!("error: {}", error.message)),
                    );
                }
                None
            }
            SessionEvent::AgentStart
            | SessionEvent::InteractionResolved { .. }
            | SessionEvent::RetryStart { .. }
            | SessionEvent::RetryEnd { .. }
            | SessionEvent::CompactionStart { .. }
            | SessionEvent::CompactionEnd { .. }
            | SessionEvent::ExtensionState { .. }
            | SessionEvent::UiDescriptors { .. }
            | SessionEvent::UiResources { .. } => None,
            _ => None,
        }
    }

    fn turn_is_target(&self, turn_id: &str) -> bool {
        self.target_turn
            .as_deref()
            .is_none_or(|target| target == turn_id)
    }
}

fn format_approval_reason(reason: &ApprovalReason) -> String {
    match reason {
        ApprovalReason::PolicyRule { rule_id, source } => {
            format!("policy rule {rule_id} ({source})")
        }
        ApprovalReason::PolicyMessage { detail } => detail.clone(),
        ApprovalReason::DangerousCommand { detail } => format!("dangerous command: {detail}"),
        ApprovalReason::WorkdirOutsideWorkspace { workdir } => {
            format!("workdir outside workspace: {workdir}")
        }
        ApprovalReason::ProtectedPath { path } => format!("protected path: {path}"),
        ApprovalReason::HookAsk { source } => format!("hook ask ({source})"),
        ApprovalReason::ToolRequested => "tool requested confirmation".to_string(),
        ApprovalReason::HostPolicy => "host policy".to_string(),
    }
}

fn format_permission_title(
    tool_name: &str,
    legacy_reason: Option<&str>,
    structured_reason: Option<&ApprovalReason>,
    suggestions: &[String],
) -> String {
    let mut details = Vec::new();
    if let Some(reason) = structured_reason {
        details.push(format_approval_reason(reason));
    } else if let Some(reason) = legacy_reason.map(str::trim).filter(|r| !r.is_empty()) {
        details.push(reason.to_string());
    }
    if !suggestions.is_empty() {
        details.push(format!("suggestions: {}", suggestions.join("; ")));
    }
    if details.is_empty() {
        tool_name.to_string()
    } else {
        format!("{tool_name} ({})", details.join("; "))
    }
}

fn emit(events: &AcpEventSink, update: SessionUpdate) {
    events(AcpEvent::Update(update));
}

fn stop_reason_to_acp(stop: &StopReason) -> Option<AcpStopReason> {
    Some(match stop {
        StopReason::EndTurn | StopReason::ToolUse | StopReason::StopSequence => {
            AcpStopReason::EndTurn
        }
        StopReason::MaxTokens => AcpStopReason::MaxTokens,
        StopReason::Cancelled => AcpStopReason::Cancelled,
        StopReason::Error => AcpStopReason::Refusal,
    })
}

fn agent_end_reason_stop(reason: &AgentEndReason) -> Option<AcpStopReason> {
    match reason {
        AgentEndReason::Cancelled => Some(AcpStopReason::Cancelled),
        AgentEndReason::Error => Some(AcpStopReason::Refusal),
        AgentEndReason::Completed | AgentEndReason::MaxTurns | AgentEndReason::Suspended => None,
    }
}

fn ui_document_text(document: &UiDocument) -> String {
    let mut lines = Vec::new();
    if let Some(title) = &document.title
        && !title.is_empty()
    {
        lines.push(title.clone());
    }
    for node in &document.body {
        render_ui_node(node, &mut lines);
    }
    lines.join("\n")
}

fn render_ui_node(node: &UiNode, out: &mut Vec<String>) {
    match node {
        UiNode::Text { text, link } => {
            let mut line = text.clone();
            if let Some(link) = link {
                if !line.is_empty() {
                    line.push(' ');
                }
                line.push_str(&format!("({link})"));
            }
            if !line.is_empty() {
                out.push(line);
            }
        }
        UiNode::Markdown { text } => {
            if !text.is_empty() {
                out.push(text.clone());
            }
        }
        UiNode::Code { language, code } => {
            if !code.is_empty() {
                let fence = language.as_deref().unwrap_or("");
                out.push(format!("```{fence}\n{code}\n```"));
            }
        }
        UiNode::Diff { path, diff } => {
            if let Some(path) = path
                && !path.is_empty()
            {
                out.push(path.clone());
            }
            if !diff.is_empty() {
                out.push(format!("```diff\n{diff}\n```"));
            }
        }
        UiNode::Row { children }
        | UiNode::Form {
            fields: children, ..
        } => {
            for child in children {
                render_ui_node(child, out);
            }
        }
        UiNode::Select {
            label,
            options,
            default,
            ..
        } => {
            let mut line = label.clone();
            if !options.is_empty() {
                line.push_str(&format!(": {}", options.join(", ")));
            }
            if let Some(default) = default {
                line.push_str(&format!(" (default: {default})"));
            }
            if !line.is_empty() {
                out.push(line);
            }
        }
        UiNode::MultiSelect {
            label,
            options,
            default,
            ..
        } => {
            let mut line = label.clone();
            if !options.is_empty() {
                line.push_str(&format!(": {}", options.join(", ")));
            }
            if !default.is_empty() {
                line.push_str(&format!(" (defaults: {})", default.join(", ")));
            }
            if !line.is_empty() {
                out.push(line);
            }
        }
        UiNode::Confirm { label, .. } | UiNode::Input { label, .. } => {
            if !label.is_empty() {
                out.push(label.clone());
            }
        }
        UiNode::List { items } => {
            for item in items {
                let mut line = item.label.clone();
                if let Some(detail) = &item.detail {
                    line.push_str(&format!(": {detail}"));
                }
                if let Some(link) = &item.link {
                    line.push_str(&format!(" ({link})"));
                }
                if !line.is_empty() {
                    out.push(line);
                }
            }
        }
        UiNode::Progress {
            label,
            current,
            total,
        } => {
            let progress = match total {
                Some(total) => format!("{current}/{total}"),
                None => current.to_string(),
            };
            match label {
                Some(label) if !label.is_empty() => out.push(format!("{label}: {progress}")),
                _ => out.push(progress),
            }
        }
    }
}

fn render_authored_blocks(blocks: &[CoreContentBlock], out: &mut Vec<ToolCallContent>) {
    for block in blocks {
        match block {
            CoreContentBlock::Text { text } => {
                if !text.is_empty() {
                    out.push(ToolCallContent::text(text.clone()));
                }
            }
            CoreContentBlock::Thinking { thinking, .. } => {
                if !thinking.is_empty() {
                    out.push(ToolCallContent::text(thinking.clone()));
                }
            }
            CoreContentBlock::ToolCall {
                id,
                name,
                arguments,
                ..
            } => {
                out.push(ToolCallContent::text(format!(
                    "tool call {name} ({id}): {arguments}"
                )));
            }
            CoreContentBlock::ToolResult { content, .. } => {
                render_authored_blocks(content, out);
            }
            CoreContentBlock::Media { media_type, .. } => {
                out.push(ToolCallContent::text(format!("[media: {media_type}]")));
            }
            CoreContentBlock::Hint { hint } => {
                if !hint.is_empty() {
                    out.push(ToolCallContent::text(hint.clone()));
                }
            }
            CoreContentBlock::Custom { kind, data } => {
                out.push(ToolCallContent::text(format!("{kind}: {data}")));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;

    fn recorder() -> (AcpEventSink, Arc<Mutex<Vec<AcpEvent>>>) {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let target = recorded.clone();
        let sink: AcpEventSink = Arc::new(move |event| target.lock().unwrap().push(event));
        (sink, recorded)
    }

    fn event(value: serde_json::Value) -> SessionEvent {
        serde_json::from_value(value).unwrap()
    }

    fn updates(recorded: &Arc<Mutex<Vec<AcpEvent>>>) -> Vec<SessionUpdate> {
        recorded
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                AcpEvent::Update(update) => Some(update.clone()),
                AcpEvent::PermissionRequest { .. } => None,
            })
            .collect()
    }

    #[test]
    fn maps_deltas_tools_permissions_and_max_tokens_stop() {
        let (sink, recorded) = recorder();
        let mut mapper = EventMapper::new(Some("t1".to_string()), None).with_always_allow(true);

        let events = [
            json!({"type": "turn_start", "turn_id": "t1", "index": 0}),
            json!({"type": "message_start", "message_id": "m1", "role": "assistant", "turn_id": "t1"}),
            json!({"type": "message_delta", "message_id": "m1", "delta": {"type": "thinking_delta", "index": 0, "delta": "plan"}}),
            json!({"type": "message_delta", "message_id": "m1", "delta": {"type": "text_delta", "index": 1, "delta": "Hel"}}),
            json!({"type": "message_delta", "message_id": "m1", "delta": {"type": "text_delta", "index": 1, "delta": "lo"}}),
            json!({"type": "message_delta", "message_id": "m1", "delta": {"type": "thinking_signature_delta", "index": 0, "delta": "sig"}}),
            json!({"type": "message_delta", "message_id": "m1", "delta": {"type": "tool_call_start", "index": 2, "id": "stream-call", "name": "ignored"}}),
            json!({
                "type": "message_end",
                "message_id": "m1",
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "plan"},
                        {"type": "text", "text": "Hello"}
                    ]
                }
            }),
            json!({"type": "message_end", "message_id": "u1", "message": {"role": "user", "content": [{"type": "text", "text": "ignored"}]}}),
            json!({"type": "tool_start", "tool_call_id": "call-1", "tool_name": "read_file", "arguments": {"path": "a.rs"}}),
            json!({"type": "tool_update", "tool_call_id": "call-1", "tool_name": "read_file", "update": {"kind": "stdout_delta", "delta": "out\n"}}),
            json!({
                "type": "tool_end",
                "tool_call_id": "call-1",
                "tool_name": "read_file",
                "result": {"content": [{"type": "text", "text": "done"}], "is_error": false},
                "is_error": false
            }),
            json!({
                "type": "interaction_pending",
                "interaction": {
                    "id": "int-1",
                    "kind": {
                        "type": "tool_approval",
                        "call_id": "call-1",
                        "tool_name": "shell",
                        "arguments": {"cmd": "ls"}
                    }
                }
            }),
            json!({"type": "turn_end", "turn_id": "t1", "index": 0, "stop_reason": "max_tokens"}),
            json!({"type": "agent_end", "reason": "completed"}),
        ];
        let mut stop = None;
        for value in events {
            stop = mapper.map_event(event(value), &sink);
        }
        assert_eq!(stop, Some(AcpStopReason::MaxTokens));

        let updates = updates(&recorded);
        assert_eq!(updates[0], SessionUpdate::thought_chunk("plan"));
        assert_eq!(updates[1], SessionUpdate::message_chunk("Hel"));
        assert_eq!(updates[2], SessionUpdate::message_chunk("lo"));
        assert!(matches!(updates[3], SessionUpdate::ToolCall { .. }));
        assert!(matches!(
            &updates[4],
            SessionUpdate::ToolCallUpdate {
                status: Some(ToolCallStatus::InProgress),
                ..
            }
        ));
        assert!(matches!(
            &updates[5],
            SessionUpdate::ToolCallUpdate {
                status: Some(ToolCallStatus::Completed),
                content: Some(_),
                ..
            }
        ));
        assert_eq!(updates.len(), 6);

        let events = recorded.lock().unwrap();
        match events.last().unwrap() {
            AcpEvent::PermissionRequest {
                interaction_id,
                tool_call,
                options,
            } => {
                assert_eq!(interaction_id, "int-1");
                assert_eq!(tool_call.tool_call_id, "call-1");
                assert_eq!(tool_call.title, "shell");
                assert_eq!(options.len(), 3);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn message_end_falls_back_when_no_deltas_were_streamed() {
        let (sink, recorded) = recorder();
        let mut mapper = EventMapper::new(None, None);
        let event = event(json!({
            "type": "message_end",
            "message_id": "m1",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "why"},
                    {"type": "text", "text": "answer"}
                ]
            }
        }));
        assert_eq!(mapper.map_event(event, &sink), None);
        let updates = updates(&recorded);
        assert_eq!(
            updates,
            vec![
                SessionUpdate::thought_chunk("why"),
                SessionUpdate::message_chunk("answer")
            ]
        );
    }

    #[test]
    fn stop_reason_waits_for_target_turn_and_maps_cancel_error_completed() {
        let (sink, _) = recorder();
        let mut mapper = EventMapper::new(Some("t2".to_string()), None);
        // Stale AgentEnd for a previous turn is ignored.
        assert_eq!(
            mapper.map_event(
                event(json!({"type": "agent_end", "reason": "completed"})),
                &sink
            ),
            None
        );
        assert_eq!(
            mapper.map_event(
                event(json!({"type": "turn_start", "turn_id": "t2", "index": 1})),
                &sink
            ),
            None
        );
        assert_eq!(
            mapper.map_event(
                event(json!({"type": "turn_end", "turn_id": "t2", "index": 1, "stop_reason": "end_turn"})),
                &sink
            ),
            None
        );
        assert_eq!(
            mapper.map_event(
                event(json!({"type": "agent_end", "reason": "completed"})),
                &sink
            ),
            Some(AcpStopReason::EndTurn)
        );

        let mut mapper = EventMapper::new(Some("t3".to_string()), None);
        mapper.map_event(
            event(json!({"type": "turn_end", "turn_id": "t3", "index": 0, "reason": "cancelled"})),
            &sink,
        );
        assert_eq!(
            mapper.map_event(
                event(json!({"type": "agent_end", "reason": "cancelled"})),
                &sink
            ),
            Some(AcpStopReason::Cancelled)
        );

        let mut mapper = EventMapper::new(None, None);
        assert_eq!(
            mapper.map_event(
                event(json!({"type": "agent_end", "reason": "error"})),
                &sink
            ),
            Some(AcpStopReason::Refusal)
        );
        let mut mapper = EventMapper::new(None, None);
        assert_eq!(
            mapper.map_event(
                event(json!({"type": "agent_end", "reason": "max_turns"})),
                &sink
            ),
            Some(AcpStopReason::EndTurn)
        );
    }

    #[test]
    fn tool_end_errors_render_fallback_content() {
        let (sink, recorded) = recorder();
        let mut mapper = EventMapper::new(None, None);
        mapper.map_event(
            event(json!({
                "type": "tool_end",
                "tool_call_id": "call-1",
                "tool_name": "shell",
                "result": {"content": [], "is_error": true},
                "is_error": true,
                "error": {"kind": "tool_error", "message": "denied"}
            })),
            &sink,
        );
        match &updates(&recorded)[0] {
            SessionUpdate::ToolCallUpdate {
                status: Some(ToolCallStatus::Failed),
                content: Some(content),
                raw_output: Some(raw),
                ..
            } => {
                assert_eq!(content, &vec![ToolCallContent::text("denied")]);
                assert_eq!(raw["isError"], true);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn error_events_surface_text_and_always_allow_is_opt_in() {
        let (sink, recorded) = recorder();
        let mut mapper = EventMapper::new(None, None);
        mapper.map_event(
            event(json!({
                "type": "error",
                "error": {"kind": "upstream", "message": "boom"}
            })),
            &sink,
        );
        assert_eq!(
            updates(&recorded),
            vec![SessionUpdate::message_chunk("error: boom")]
        );

        mapper.map_event(
            event(json!({
                "type": "interaction_pending",
                "interaction": {
                    "id": "int-1",
                    "kind": {
                        "type": "tool_approval",
                        "call_id": "call-1",
                        "tool_name": "shell",
                        "arguments": {}
                    }
                }
            })),
            &sink,
        );
        let options = match recorded.lock().unwrap().last().unwrap() {
            AcpEvent::PermissionRequest { options, .. } => options.clone(),
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(
            options
                .iter()
                .map(|option| option.option_id.as_str())
                .collect::<Vec<_>>(),
            vec!["allow_once", "reject_once"]
        );

        let document: UiDocument = serde_json::from_value(json!({
            "title": "Confirm",
            "body": [
                {"type": "text", "text": "proceed?"},
                {"type": "markdown", "text": "**Note**: check diff"},
                {"type": "confirm", "id": "ok", "label": "Yes"}
            ]
        }))
        .unwrap();
        let (sink, recorded) = recorder();
        mapper.map_extension_ui("demo", &document, &sink);
        assert_eq!(
            updates(&recorded),
            vec![SessionUpdate::message_chunk(
                "extension ui (demo): Confirm\nproceed?\n**Note**: check diff\nYes"
            )]
        );
    }

    #[test]
    fn user_input_interaction_is_ignored_without_client() {
        let (sink, recorded) = recorder();
        let mut mapper = EventMapper::new(None, None);
        let stop = mapper.map_event(
            event(json!({
                "type": "interaction_pending",
                "interaction": {"id": "int-1", "kind": {"type": "user_input", "prompt": "name?"}}
            })),
            &sink,
        );
        assert_eq!(stop, None);
        assert!(recorded.lock().unwrap().is_empty());
    }
}
