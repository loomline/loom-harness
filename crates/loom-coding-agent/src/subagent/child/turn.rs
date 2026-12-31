use std::collections::HashSet;
use std::sync::Arc;

use futures::StreamExt;
use loom_core::{AgentEndReason, AgentEvent, ContentBlock, LoomError, Message, Role};
use loom_ext::abi::AbiExecutionScope;
use loom_ext_host::CompositeExtensionHost;
use loom_runtime::RuntimeRequestProjector;
use loom_runtime::session::{SteerOrigin, SteerRouter};
use loom_session::{EntryKind, SessionStore, record_usage};
use loom_subagent::{ScopedHandlePolicy, SubagentProgress};
use serde_json::json;

use super::super::SubagentHost;
use super::super::child_helpers::{append_child_entry, assistant_text, synthetic_tool_result};
use super::super::notifications::SubagentNotifications;
use super::{RawChildRun, SteerGuard};

#[derive(Clone, Copy)]
enum ChildUserMessagePhase {
    InitialPrompt,
    Steer,
    HookInjected,
}

pub(super) struct ChildTurnContext<'a> {
    pub(super) child_session_id: &'a str,
    pub(super) child_model: &'a str,
    pub(super) store: &'a dyn SessionStore,
    pub(super) handle_policy: &'a ScopedHandlePolicy,
    pub(super) notifications: &'a SubagentNotifications,
    pub(super) child_projector: &'a RuntimeRequestProjector,
    pub(super) child_lifecycle: Option<&'a (Arc<CompositeExtensionHost>, AbiExecutionScope)>,
    pub(super) steer_router: &'a SteerRouter,
    pub(super) steer_guard: SteerGuard,
    pub(super) progress: Option<SubagentProgress>,
    pub(super) initial_input_empty: bool,
}

pub(super) async fn drive_child_turn(
    host: &SubagentHost,
    mut ctx: ChildTurnContext<'_>,
    mut stream: impl futures::Stream<Item = AgentEvent> + Unpin,
) -> Result<RawChildRun, LoomError> {
    let mut tool_results: Vec<ContentBlock> = Vec::new();
    let mut result_ids: HashSet<String> = HashSet::new();
    let mut pending_calls: Vec<(String, String)> = Vec::new();
    let mut last_assistant_text = String::new();
    let mut end_reason: Option<AgentEndReason> = None;
    let mut stream_error: Option<LoomError> = None;
    let mut user_phase = if ctx.initial_input_empty {
        ChildUserMessagePhase::HookInjected
    } else {
        ChildUserMessagePhase::InitialPrompt
    };
    while let Some(event) = stream.next().await {
        let step: Result<(), LoomError> = ctx.notifications.serialize_child_event(|| {
            let step: Result<(), LoomError> = (|| {
                match &event {
                    AgentEvent::TurnStart { turn } if *turn > 1 => {
                        user_phase = ChildUserMessagePhase::Steer;
                        ctx.steer_router.sync_from_core();
                    }
                    AgentEvent::MessageStart { message } if message.role == Role::Assistant => {
                        user_phase = ChildUserMessagePhase::HookInjected;
                        ctx.steer_router.sync_from_core();
                    }
                    AgentEvent::MessageEnd { message } => {
                        if message.role == Role::User {
                            // The host persists the initial prompt itself;
                            // turn > 1 pre-assistant messages are delivered
                            // steers; post-assistant / post-TurnEnd messages
                            // are `on_turn_end` / `before_settle` hook
                            // injections persisted canonically.
                            match user_phase {
                                ChildUserMessagePhase::InitialPrompt => {
                                    user_phase = ChildUserMessagePhase::HookInjected;
                                }
                                ChildUserMessagePhase::Steer => {
                                    if let Some(origin) =
                                        ctx.steer_router.consume_delivered(message)
                                        && origin == SteerOrigin::User
                                        && !loom_session::is_subagent_notification_message(message)
                                    {
                                        append_child_entry(
                                            ctx.store,
                                            ctx.child_session_id,
                                            ctx.handle_policy,
                                            EntryKind::Message {
                                                message: message.clone(),
                                            },
                                        )?;
                                    }
                                }
                                ChildUserMessagePhase::HookInjected => {
                                    append_child_entry(
                                        ctx.store,
                                        ctx.child_session_id,
                                        ctx.handle_policy,
                                        EntryKind::Message {
                                            message: message.clone(),
                                        },
                                    )?;
                                }
                            }
                        } else {
                            if message.role == Role::Assistant {
                                let text = assistant_text(message);
                                if !text.is_empty() {
                                    last_assistant_text = text;
                                }
                                for block in &message.content {
                                    if let ContentBlock::ToolCall { id, name, .. } = block {
                                        pending_calls.push((id.clone(), name.clone()));
                                    }
                                }
                            }
                            if message.role == Role::Tool {
                                let mut delivered = Vec::new();
                                for block in &message.content {
                                    if let ContentBlock::ToolResult { tool_call_id, .. } = block {
                                        result_ids.insert(tool_call_id.clone());
                                        delivered.push(tool_call_id.clone());
                                    }
                                }
                                if !delivered.is_empty() {
                                    tool_results.retain(|block| match block {
                                        ContentBlock::ToolResult { tool_call_id, .. } => {
                                            !delivered.contains(tool_call_id)
                                        }
                                        _ => true,
                                    });
                                }
                            }
                            append_child_entry(
                                ctx.store,
                                ctx.child_session_id,
                                ctx.handle_policy,
                                EntryKind::Message {
                                    message: message.clone(),
                                },
                            )?;
                            if let Some(usage) = message.usage {
                                record_usage(
                                    ctx.store,
                                    ctx.child_session_id,
                                    &usage,
                                    Some(ctx.child_model),
                                )?;
                            }
                        }
                    }
                    AgentEvent::ToolExecutionUpdate {
                        tool_name, update, ..
                    } => {
                        if let Some(progress) = &ctx.progress {
                            progress(json!({
                                "kind": "subagent_tool_update",
                                "tool": tool_name,
                                "update": update,
                            }));
                        }
                    }
                    AgentEvent::ToolExecutionEnd {
                        tool_call_id,
                        tool_name,
                        result,
                        is_error,
                    } => {
                        if let Some(progress) = &ctx.progress {
                            progress(json!({
                                "kind": "subagent_tool_end",
                                "tool": tool_name,
                                "is_error": is_error,
                            }));
                        }
                        if result_ids.insert(tool_call_id.clone()) {
                            tool_results.push(ContentBlock::from_tool_result(
                                tool_call_id.clone(),
                                Some(tool_name.clone()),
                                result,
                            ));
                        }
                    }
                    AgentEvent::TurnEnd { .. } => {
                        user_phase = ChildUserMessagePhase::HookInjected;
                        if !tool_results.is_empty() {
                            let blocks = std::mem::take(&mut tool_results);
                            append_child_entry(
                                ctx.store,
                                ctx.child_session_id,
                                ctx.handle_policy,
                                EntryKind::Message {
                                    message: Message::tool_results(blocks),
                                },
                            )?;
                        }
                        pending_calls.retain(|(id, _)| !result_ids.contains(id));
                    }
                    AgentEvent::CompactionEnd {
                        outcome: loom_core::CompactionOutcome::Compacted,
                        ..
                    } => {
                        ctx.child_projector.discard_staged();
                    }
                    AgentEvent::AgentEnd { reason } => {
                        end_reason = Some(reason.clone());
                    }
                    AgentEvent::Error { error } if stream_error.is_none() => {
                        stream_error = Some(error.clone());
                    }
                    _ => {}
                }
                Ok(())
            })();
            if step.is_ok() && !host.emit_child_turn_event(ctx.child_session_id, &event) {
                ctx.notifications
                    .emit_child_event(ctx.child_session_id, &event);
            }
            step
        });
        step?;
        if let Some((ext_host, scope)) = ctx.child_lifecycle {
            super::super::derive::forward_child_lifecycle(ext_host, &event, ctx.child_model, scope)
                .await;
        }
    }
    // The loop no longer consumes steering input; release the handle before
    // tail persistence so concurrent send_message observes the finished run and
    // resumes instead of queueing unconsumed input.
    ctx.steer_guard.release();
    // Finalize any pending tool calls so the persisted child session remains
    // provider-valid and can be inspected after delegation returns.
    if !tool_results.is_empty() {
        let blocks = std::mem::take(&mut tool_results);
        append_child_entry(
            ctx.store,
            ctx.child_session_id,
            ctx.handle_policy,
            EntryKind::Message {
                message: Message::tool_results(blocks),
            },
        )?;
    }
    let synthetic_result = synthetic_tool_result(end_reason.as_ref());
    let synthetic: Vec<ContentBlock> = pending_calls
        .into_iter()
        .filter(|(id, _)| !result_ids.contains(id))
        .map(|(id, name)| ContentBlock::from_tool_result(id, Some(name), &synthetic_result))
        .collect();
    if !synthetic.is_empty() {
        append_child_entry(
            ctx.store,
            ctx.child_session_id,
            ctx.handle_policy,
            EntryKind::Message {
                message: Message::tool_results(synthetic),
            },
        )?;
    }
    Ok(RawChildRun {
        last_assistant_text,
        end_reason,
        stream_error,
    })
}
