//! Session turns, compaction, and branching.

use std::collections::HashSet;

use futures::StreamExt;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, CompactionOutcome,
    CompactionTrigger, ContentBlock, LoomError, Message, Role,
};
use loom_session::compaction::compact_session_with_options_and_cancel;
use loom_session::{
    CompactionOptions, EntryKind, SessionEntry, limit_context_media, needs_compaction_with_usage,
    record_prompt_snapshot, record_usage,
};

use crate::compaction::latest_relevant_usage;
use crate::config;
use crate::prompt::system_prompt_for_with_trust_and_config_dir;
use crate::session_build::tool_names_from_definitions;

use super::CodingSession;

enum TurnMode {
    Prompt,
    Wake,
}

impl CodingSession {
    async fn apply_runtime_model_selection(&mut self) -> Result<(), LoomError> {
        let previous_provider = self.resolved.provider.clone();
        let previous_model = self.resolved.model.clone();
        let trigger = Some(self.extension_runtime.last_trigger());
        let api_key_store = self.services.api_key_store();
        let changed = config::apply_selection_hooks_async(
            &self.hooks,
            &self.catalog,
            &mut self.config,
            &mut self.resolved,
            trigger,
            &|key| api_key_store.get(key),
        )
        .await?;
        if !changed {
            return Ok(());
        }
        if (self.resolved.provider != previous_provider || self.resolved.model != previous_model)
            && self.provider_override.is_none()
        {
            self.provider = self.select_provider_for(&self.resolved)?;
        }
        self.rebuild_current_agent();
        Ok(())
    }

    /// Drive one user turn.
    pub async fn run_turn<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: impl Into<AgentInput>,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let input: AgentInput = input.into();
        self.notifications.clear_wake_inputs();
        self.notifications.reset_wake_turns();
        self.extension_runtime.note_user_prompt();
        self.extension_runtime.set_last_trigger("user");
        self.extension_runtime
            .set_root_scope(Some(self.main_scope()));
        let sink = self.services.event_sink();
        let mut forward = |event: &AgentEvent| {
            on_event(event);
            if let Some(sink) = &sink {
                sink.on_event(event);
            }
        };
        let result = self
            .run_turn_inner(input, TurnMode::Prompt, cancel, &mut forward)
            .await;
        self.process_controls_keep_result(result).await
    }

    /// Drive a wake turn for a background-child notification. The notification
    /// entry is already persisted, so no user message is appended; the agent
    /// consumes the updated projection with an empty input.
    pub async fn run_wake_turn<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let extension_trigger = self.extension_runtime.match_wake_trigger(&input);
        if extension_trigger.is_none() {
            self.notifications.begin_wake_turn(&input);
        }
        let trigger = extension_trigger.unwrap_or_else(|| {
            if loom_session::is_subagent_notification_message(&input.to_user_message()) {
                "subagent".to_string()
            } else {
                "background".to_string()
            }
        });
        self.extension_runtime.set_last_trigger(trigger);
        self.extension_runtime
            .set_root_scope(Some(self.main_scope()));
        let sink = self.services.event_sink();
        let mut forward = |event: &AgentEvent| {
            on_event(event);
            if let Some(sink) = &sink {
                sink.on_event(event);
            }
        };
        let result = self
            .run_turn_inner(AgentInput::default(), TurnMode::Wake, cancel, &mut forward)
            .await;
        self.process_controls_keep_result(result).await
    }

    async fn run_turn_inner<F: FnMut(&AgentEvent) + ?Sized>(
        &mut self,
        input: AgentInput,
        mode: TurnMode,
        cancel: CancellationToken,
        on_event: &mut F,
    ) -> Result<AgentEndReason, LoomError> {
        let mut turn_guard = self.extension_runtime.begin_turn_guard(cancel.clone());
        self.apply_runtime_model_selection().await?;
        // Approvals remembered by the broker while the previous turn held the
        // backend lock become in-memory rules before the next agent run.
        self.apply_pending_approval_rules();
        // MCP connections may have completed since the last turn; pick up new
        // tools/groups before building the prompt snapshot and model request.
        let mcp_changed = {
            let mut manager = self.mcp.lock().await;
            manager.ensure_ready().await
        };
        if mcp_changed {
            let _ = self.rebuild_current();
        }

        let compaction_config = config::compaction_config(&self.resolved, &self.config);
        let session = self.load_session()?;
        let relevant_usage = latest_relevant_usage(&session)?;
        let projected = session.project()?;
        if needs_compaction_with_usage(
            &projected,
            &compaction_config,
            relevant_usage.map(|usage| usage.prompt_tokens()),
        ) {
            // Surface the pre-turn compaction as protocol events; otherwise the
            // transcript is rewritten silently and clients only see the
            // middleware's later skipped threshold check.
            let estimated_tokens = match relevant_usage {
                Some(usage) => usize::try_from(usage.prompt_tokens()).unwrap_or(usize::MAX),
                None => {
                    let request = loom_core::ModelRequest {
                        model: self.resolved.model.clone(),
                        system: None,
                        messages: projected.clone(),
                        tools: self.active_tool_definitions(),
                        params: self.resolved.params.clone(),
                        cancel: CancellationToken::new(),
                    };
                    loom_compaction::estimate_request_tokens(&request)
                }
            };
            let trigger = CompactionTrigger::Threshold { estimated_tokens };
            on_event(&AgentEvent::CompactionStart {
                trigger: trigger.clone(),
            });
            // A usage-based trigger can fire while the local character estimate
            // is still under threshold, so compact forcefully once triggered.
            match self.compact_with_cancel(true, cancel.clone()).await {
                Ok(Some(_)) => on_event(&AgentEvent::CompactionEnd {
                    trigger,
                    outcome: CompactionOutcome::Compacted,
                    error: None,
                }),
                Ok(None) => on_event(&AgentEvent::CompactionEnd {
                    trigger,
                    outcome: CompactionOutcome::Skipped,
                    error: None,
                }),
                Err(error) => {
                    on_event(&AgentEvent::CompactionEnd {
                        trigger,
                        outcome: CompactionOutcome::Failed,
                        error: Some(error.clone()),
                    });
                    return Err(error);
                }
            }
        }
        let mut context = self.project()?;
        // Truncate older large tool results in the request projection only; the
        // session log keeps the original entries.
        context = loom_session::microcompact_messages(
            &context,
            &loom_session::MicroCompactionConfig::default(),
        );
        // Cap older images in the model-visible request only; the session log
        // keeps every original media block.
        limit_context_media(
            &mut context,
            self.config.media.resolved_max_context_images(),
        );

        let store = self.store.clone();
        let session_id = self.session_id.clone();
        let (agent_input, mut expect_initial_echo) = match mode {
            TurnMode::Prompt => {
                store.append(
                    &session_id,
                    EntryKind::Message {
                        message: input.to_user_message(),
                    },
                )?;
                let non_empty = !input.is_empty();
                (input, non_empty)
            }
            TurnMode::Wake => (AgentInput::default(), false),
        };

        let agent = self.agent.clone();
        let pending = self.pending_steering.clone();
        self.prompt_capture.reset();
        self.extension_runtime.set_steerable(true);
        let mut stream = agent.run(context, agent_input, cancel);
        let mut turn_tool_results: Vec<ContentBlock> = Vec::new();
        let mut result_ids: HashSet<String> = HashSet::new();
        let mut pending_calls: Vec<(String, String)> = Vec::new();
        let mut end_reason: Option<AgentEndReason> = None;

        while let Some(event) = stream.next().await {
            match &event {
                AgentEvent::ToolExecutionEnd {
                    tool_call_id,
                    tool_name,
                    result,
                    is_error,
                } => {
                    if result_ids.insert(tool_call_id.clone()) {
                        turn_tool_results.push(ContentBlock::tool_result(
                            tool_call_id.clone(),
                            Some(tool_name.clone()),
                            result.content.clone(),
                            *is_error,
                        ));
                    }
                }
                AgentEvent::MessageEnd { message } => {
                    if message.role == Role::User {
                        // The core agent echoes the initial input and only
                        // actually delivered steered inputs as user messages.
                        // Persist a steered input when it is delivered so
                        // undelivered steering cannot enter the session log.
                        if expect_initial_echo {
                            expect_initial_echo = false;
                        } else {
                            let delivered = {
                                let mut queue = pending.lock().unwrap_or_else(|e| e.into_inner());
                                if queue
                                    .first()
                                    .is_some_and(|s| s.to_user_message() == *message)
                                {
                                    queue.remove(0);
                                    true
                                } else {
                                    false
                                }
                            };
                            let extension_steered =
                                self.extension_runtime.consume_steered_message(message);
                            // Notification-framed wake inputs are persisted as
                            // SubagentNotification entries before delivery, so
                            // steering them must not duplicate a user message.
                            // Steering them into an active turn is not a wake
                            // turn either, so return their reserved wake slot.
                            if delivered {
                                if loom_session::is_subagent_notification_message(message) {
                                    self.notifications.release_steered(message);
                                } else if !extension_steered {
                                    store.append(
                                        &session_id,
                                        EntryKind::Message {
                                            message: message.clone(),
                                        },
                                    )?;
                                }
                            }
                            self.extension_runtime
                                .clear_local_user_pending_if_drained(&pending);
                        }
                    } else {
                        if message.role == Role::Assistant {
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
                                turn_tool_results.retain(|block| match block {
                                    ContentBlock::ToolResult { tool_call_id, .. } => {
                                        !delivered.contains(tool_call_id)
                                    }
                                    _ => true,
                                });
                            }
                        }
                        store.append(
                            &session_id,
                            EntryKind::Message {
                                message: message.clone(),
                            },
                        )?;
                        if let Some(usage) = message.usage {
                            record_usage(
                                store.as_ref(),
                                &session_id,
                                &usage,
                                Some(self.resolved.model.as_str()),
                            )?;
                        }
                    }
                }
                AgentEvent::TurnEnd { .. } => {
                    if !turn_tool_results.is_empty() {
                        let blocks = std::mem::take(&mut turn_tool_results);
                        store.append(
                            &session_id,
                            EntryKind::Message {
                                message: Message::tool_results(blocks),
                            },
                        )?;
                    }
                    pending_calls.retain(|(id, _)| !result_ids.contains(id));
                }
                AgentEvent::AgentEnd { reason } => {
                    turn_guard.end_reason(Some(reason));
                    end_reason = Some(reason.clone());
                }
                _ => {}
            }
            on_event(&event);
        }
        self.extension_runtime.set_steerable(false);
        turn_guard.end_reason(end_reason.as_ref());
        turn_guard.finish();

        // Some run-end paths can leave persisted assistant tool calls
        // unanswered. Flush any results that were observed, then synthesize an
        // error result for every call still without one so the session
        // transcript and model-visible projection remain provider-valid.
        if !turn_tool_results.is_empty() {
            let blocks = std::mem::take(&mut turn_tool_results);
            store.append(
                &session_id,
                EntryKind::Message {
                    message: Message::tool_results(blocks),
                },
            )?;
        }
        let synthetic_reason = match end_reason {
            Some(AgentEndReason::Cancelled) => "tool call cancelled",
            Some(AgentEndReason::Error) => "tool call aborted: agent run ended with error",
            Some(AgentEndReason::MaxTurns) => "tool call not completed: maximum turns reached",
            Some(AgentEndReason::Completed) | None => "tool call ended without a result",
        };
        let synthetic: Vec<ContentBlock> = pending_calls
            .into_iter()
            .filter(|(id, _)| !result_ids.contains(id))
            .map(|(id, name)| {
                ContentBlock::tool_result(
                    id,
                    Some(name),
                    vec![ContentBlock::text(synthetic_reason)],
                    true,
                )
            })
            .collect();
        if !synthetic.is_empty() {
            store.append(
                &session_id,
                EntryKind::Message {
                    message: Message::tool_results(synthetic),
                },
            )?;
        }

        // Record the prompt that was actually sent to the provider (after
        // request-time hooks and middleware), not a pre-run static rebuild.
        let (prompt, sections, tools) = match self.prompt_capture.snapshot() {
            Some(captured) => {
                let tools = captured.tools.unwrap_or_else(|| {
                    let definitions = self.toolkit.active_definitions();
                    tool_names_from_definitions(&definitions)
                });
                (captured.prompt, captured.sections, tools)
            }
            None => {
                let definitions = self.toolkit.active_definitions();
                let prompt = system_prompt_for_with_trust_and_config_dir(
                    &self.workspace,
                    &definitions,
                    &self.resources,
                    &self.plan,
                    self.config.trust_project,
                    self.services.config_dir(),
                );
                (
                    prompt.render(),
                    prompt.sections,
                    tool_names_from_definitions(&definitions),
                )
            }
        };
        record_prompt_snapshot(
            self.store.as_ref(),
            &self.session_id,
            &prompt,
            &sections,
            &tools,
        )?;

        end_reason.ok_or_else(|| LoomError::session("agent stream ended without agent_end"))
    }

    pub async fn compact(&mut self, force: bool) -> Result<Option<SessionEntry>, LoomError> {
        self.compact_with_cancel(force, CancellationToken::new())
            .await
    }

    pub async fn compact_with_cancel(
        &mut self,
        force: bool,
        cancel: CancellationToken,
    ) -> Result<Option<SessionEntry>, LoomError> {
        self.compact_with_options_and_cancel(force, None, cancel)
            .await
    }

    pub(crate) async fn compact_with_options_and_cancel(
        &mut self,
        force: bool,
        instructions: Option<String>,
        cancel: CancellationToken,
    ) -> Result<Option<SessionEntry>, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let compaction_config = config::compaction_config(&self.resolved, &self.config);
        let summarizer = self.services.summarizer(
            self.provider.clone(),
            &self.resolved,
            self.budget.clone(),
            Some(cancel.clone()),
        );
        let options = CompactionOptions {
            force,
            instructions,
            ..CompactionOptions::default()
        };
        compact_session_with_options_and_cancel(
            self.store.as_ref(),
            &self.session_id,
            &compaction_config,
            summarizer.as_ref(),
            &options,
            &cancel,
        )
        .await
    }

    /// Read the session entry tree with the active path marked.
    pub fn tree(&self) -> Result<loom_session::SessionTree, LoomError> {
        let session = self.load_session()?;
        loom_session::session_tree(&session)
    }

    /// Switch the active leaf to `entry_id` without generating a branch summary.
    pub async fn switch_leaf(
        &mut self,
        entry_id: &str,
        summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        self.switch_leaf_with_cancel(entry_id, summarize, CancellationToken::new())
            .await
    }

    /// Switch the active leaf append-only. When `summarize` is true the
    /// abandoned branch is summarized; when false no provider request is made.
    pub async fn switch_leaf_with_cancel(
        &mut self,
        entry_id: &str,
        summarize: bool,
        cancel: CancellationToken,
    ) -> Result<Option<String>, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        self.check_session_mutation_before_tree(entry_id)?;
        self.extension_runtime.cancel_all_jobs();
        if !summarize {
            let outcome =
                loom_session::switch_leaf(self.store.as_ref(), &self.session_id, entry_id)?;
            let _ = self.extension_runtime.recover_abandoned_jobs();
            return Ok(outcome.summary_entry.and_then(|entry| match entry.kind {
                EntryKind::BranchSummary { summary, .. } => Some(summary),
                _ => None,
            }));
        }
        let summarizer = self.services.summarizer(
            self.provider.clone(),
            &self.resolved,
            self.budget.clone(),
            Some(cancel),
        );
        let compaction = config::compaction_config(&self.resolved, &self.config);
        let budget = (compaction.context_window > 0).then(|| compaction.input_budget());
        let outcome = loom_session::switch_leaf_with_summary_with_budget(
            self.store.as_ref(),
            &self.session_id,
            entry_id,
            budget,
            summarizer.as_ref(),
        )
        .await?;
        let _ = self.extension_runtime.recover_abandoned_jobs();
        Ok(outcome.summary_entry.and_then(|entry| match entry.kind {
            EntryKind::BranchSummary { summary, .. } => Some(summary),
            _ => None,
        }))
    }

    pub async fn fork(&mut self, entry_id: &str) -> Result<Option<String>, LoomError> {
        self.fork_with_cancel(entry_id, CancellationToken::new())
            .await
    }

    pub async fn fork_with_cancel(
        &mut self,
        entry_id: &str,
        cancel: CancellationToken,
    ) -> Result<Option<String>, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        self.check_session_mutation_before_fork(entry_id)?;
        self.extension_runtime.cancel_all_jobs();
        let summarizer = self.services.summarizer(
            self.provider.clone(),
            &self.resolved,
            self.budget.clone(),
            Some(cancel),
        );
        let compaction = config::compaction_config(&self.resolved, &self.config);
        let budget = (compaction.context_window > 0).then(|| compaction.input_budget());
        let outcome = loom_session::fork_with_summary_with_budget(
            self.store.as_ref(),
            &self.session_id,
            entry_id,
            budget,
            summarizer.as_ref(),
        )
        .await?;
        let _ = self.extension_runtime.recover_abandoned_jobs();
        Ok(outcome.summary_entry.and_then(|entry| match entry.kind {
            EntryKind::BranchSummary { summary, .. } => Some(summary),
            _ => None,
        }))
    }
}
