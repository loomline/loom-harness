use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind,
    LoomError, Message, PromptSection, Role, ToolDefinition,
};
use loom_session::{
    EntryKind, MicroCompactionConfig, limit_context_media, microcompact_messages,
    record_prompt_snapshot, record_usage,
};
use loom_subagent::{
    ChildAgentRunner, ChildFinalizeContext, ChildRunEndKind, ChildRunResult, ChildRunSpec,
    ChildSessionHandle, ChildSessionLauncher, ChildSessionSpec, SubagentProgress,
};
use serde_json::json;

use crate::config::WorktreeCleanup;
use crate::session_build::tool_names_from_definitions;
use loom_runtime::session::SteerHandle;

use super::derive::{child_runtime_middlewares, derive_child_context};
use super::notifications::notifications_for_context;
use super::spawn::child_metadata;
use super::worktree::{
    apply_cleanup_warning, cleanup_warning, combine_warning_diff, format_worktree_diff,
    worktree_diff_summary, worktree_path_for,
};
use super::{HostInner, SubagentContext, SubagentHost, host_from_inner};

const SUBAGENT_PROMPT: &str = "Complete the delegated task and return a concise final answer.";
const SUBAGENT_PROMPT_LEAF: &str =
    "Complete the delegated task and return a concise final answer; you cannot delegate further.";

enum WorktreeChoice {
    Flag(bool),
    FromChildMetadata,
}

#[derive(Clone, Copy)]
enum ChildFinalization {
    Inline,
    Deferred,
}

struct RawChildRun {
    last_assistant_text: String,
    end_reason: Option<AgentEndReason>,
    stream_error: Option<LoomError>,
}

/// Applies the worktree cleanup policy exactly once: explicit finalization
/// consumes the guard, while Drop handles a run future dropped on timeout or
/// cancellation before it could finalize.
struct WorktreeFinalizer {
    workspace: PathBuf,
    worktree_path: Option<PathBuf>,
    cleanup: WorktreeCleanup,
    active: bool,
}

impl WorktreeFinalizer {
    fn new(workspace: PathBuf, worktree_path: Option<PathBuf>, cleanup: WorktreeCleanup) -> Self {
        Self {
            workspace,
            worktree_path,
            cleanup,
            active: true,
        }
    }

    fn finalize(
        mut self,
        result: Result<ChildRunResult, LoomError>,
    ) -> Result<ChildRunResult, LoomError> {
        self.active = false;
        let success = result.is_ok();
        let warning = cleanup_warning(
            self.cleanup,
            success,
            &self.workspace,
            self.worktree_path.as_deref(),
        );
        apply_cleanup_warning(result, warning)
    }
}

impl Drop for WorktreeFinalizer {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // The run produced no result: apply the failure cleanup policy.
        let _ = cleanup_warning(
            self.cleanup,
            false,
            &self.workspace,
            self.worktree_path.as_deref(),
        );
    }
}

fn upgrade_host(inner: &Weak<HostInner>) -> Result<SubagentHost, LoomError> {
    inner
        .upgrade()
        .map(host_from_inner)
        .ok_or_else(|| LoomError::new(ErrorKind::Internal, "subagent host is not available"))
}

/// Background launcher that references the host weakly so the runtime's
/// child registry cannot form an ownership cycle with the host.
pub(crate) struct HostChildLauncher {
    inner: Weak<HostInner>,
    worktree: bool,
}

#[async_trait]
impl ChildSessionLauncher for HostChildLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        upgrade_host(&self.inner)?
            .spawn_child_with_worktree_inner(spec, self.worktree, false)
            .await
    }

    async fn abort_child(&self, child_session_id: &str) -> Result<(), LoomError> {
        if let Ok(host) = upgrade_host(&self.inner) {
            host.abort_spawned_child(child_session_id, self.worktree);
        }
        Ok(())
    }
}

/// Background runner that references the host weakly so finished or stopped
/// children never keep the session host alive.
pub(crate) struct HostChildRunner {
    inner: Weak<HostInner>,
    worktree: bool,
}

#[async_trait]
impl ChildAgentRunner for HostChildRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        upgrade_host(&self.inner)?
            .run_child_with_worktree_deferred(&spec, self.worktree, cancel, progress)
            .await
    }

    async fn resume_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        upgrade_host(&self.inner)?
            .resume_child_with_worktree_deferred(&spec, cancel, progress)
            .await
    }

    fn steer_child(&self, child_session_id: &str, input: &str) -> Result<bool, LoomError> {
        upgrade_host(&self.inner)?.steer_child(child_session_id, input)
    }

    fn finalize_child(&self, context: ChildFinalizeContext<'_>) -> Option<String> {
        upgrade_host(&self.inner)
            .ok()
            .and_then(|host| host.finalize_child_run(context))
    }
}

/// Removes a child's steer handle when the run future ends, including on
/// cancellation, panic, or error.
struct SteerGuard {
    inner: Weak<HostInner>,
    child_session_id: String,
    active: bool,
}

impl SteerGuard {
    fn new(inner: &Arc<HostInner>, child_session_id: &str) -> Self {
        Self {
            inner: Arc::downgrade(inner),
            child_session_id: child_session_id.to_string(),
            active: true,
        }
    }

    /// Stop accepting steering as soon as the agent loop stops consuming
    /// input, before tail persistence. Idempotent so Drop remains the panic
    /// fallback without removing a newer run's handle.
    fn release(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(inner) = self.inner.upgrade() {
            inner
                .steers
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&self.child_session_id);
        }
    }
}

impl Drop for SteerGuard {
    fn drop(&mut self) {
        self.release();
    }
}

impl SubagentHost {
    pub(crate) fn background_launcher(&self, worktree: bool) -> Arc<dyn ChildSessionLauncher> {
        Arc::new(HostChildLauncher {
            inner: Arc::downgrade(&self.inner),
            worktree,
        })
    }

    pub(crate) fn background_runner(&self, worktree: bool) -> Arc<dyn ChildAgentRunner> {
        Arc::new(HostChildRunner {
            inner: Arc::downgrade(&self.inner),
            worktree,
        })
    }

    /// Run a child agent loop in the parent workspace or a fresh git worktree.
    pub async fn run_child_with_worktree(
        &self,
        spec: &ChildRunSpec,
        worktree: bool,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.run_child_attempt(
            spec,
            WorktreeChoice::Flag(worktree),
            cancel,
            progress,
            false,
            ChildFinalization::Inline,
        )
        .await
    }

    pub(crate) async fn run_child_with_worktree_deferred(
        &self,
        spec: &ChildRunSpec,
        worktree: bool,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.run_child_attempt(
            spec,
            WorktreeChoice::Flag(worktree),
            cancel,
            progress,
            false,
            ChildFinalization::Deferred,
        )
        .await
    }

    /// Resume a finished child session by running another turn on its existing
    /// transcript and workspace without creating a new session or link record.
    pub async fn resume_child_with_worktree(
        &self,
        spec: &ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.run_child_attempt(
            spec,
            WorktreeChoice::FromChildMetadata,
            cancel,
            progress,
            true,
            ChildFinalization::Inline,
        )
        .await
    }

    pub(crate) async fn resume_child_with_worktree_deferred(
        &self,
        spec: &ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.run_child_attempt(
            spec,
            WorktreeChoice::FromChildMetadata,
            cancel,
            progress,
            true,
            ChildFinalization::Deferred,
        )
        .await
    }

    /// Finalize host-owned resources for one runtime child run. The runtime
    /// invokes this exactly once on every exit path; diff computation happens
    /// before cleanup removes the worktree.
    pub(crate) fn finalize_child_run(&self, context: ChildFinalizeContext<'_>) -> Option<String> {
        let root = self.context().ok()?;
        let session = root.store.load(context.child_session_id).ok()?;
        let metadata = child_metadata(&session)?;
        let parent_id = metadata
            .parent_session_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())?;
        let parent_context = self.context_for(parent_id).ok()?;
        let worktree_path = match metadata.worktree_path.clone() {
            Some(path) => Some(path),
            None if metadata.worktree => {
                worktree_path_for(&parent_context.workspace, context.child_session_id).ok()
            }
            None => None,
        };
        let diff = worktree_path
            .as_deref()
            .filter(|path| path.is_dir())
            .map(|path| match worktree_diff_summary(path) {
                Ok(diff) => format_worktree_diff(path, &diff),
                Err(error) => format!("warning: {error}"),
            });
        let success = matches!(context.kind, ChildRunEndKind::Completed);
        let warning = cleanup_warning(
            parent_context.config.subagent.resolved_worktree_cleanup(),
            success,
            &parent_context.workspace,
            worktree_path.as_deref(),
        );
        let summary = combine_warning_diff(warning, diff);
        if parent_context
            .config
            .subagent
            .resolved_child_session_cleanup()
            .deletes_on_failure()
            && matches!(
                context.kind,
                ChildRunEndKind::Failed | ChildRunEndKind::TimedOut
            )
        {
            // Parent logs are append-only, so a deleted failed child leaves
            // its parent-side ParentChildRecord in place.
            let _ = parent_context.store.delete(context.child_session_id);
        }
        summary
    }

    async fn run_child_attempt(
        &self,
        spec: &ChildRunSpec,
        worktree: WorktreeChoice,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
        resume: bool,
        finalization: ChildFinalization,
    ) -> Result<ChildRunResult, LoomError> {
        let root = self.context()?;
        let child_session_id = spec.child_session_id.as_str();
        let metadata = {
            let session = root.store.load(child_session_id)?;
            child_metadata(&session).ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_session_id}` has no subagent metadata"),
                )
            })?
        };
        let parent_session_id = metadata
            .parent_session_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "child session `{child_session_id}` metadata is missing parent_session_id"
                    ),
                )
            })?;
        let parent_context = self.context_for(&parent_session_id)?;
        let worktree_path =
            resolve_worktree(&parent_context, &metadata, child_session_id, &worktree)?;
        // Direct callers keep the RAII guard; runtime runners defer cleanup to
        // the host finalizer so timeout, cancellation, and dropped futures
        // clean up exactly once through the contract.
        let finalizer = match finalization {
            ChildFinalization::Inline => Some(WorktreeFinalizer::new(
                parent_context.workspace.clone(),
                worktree_path.clone(),
                parent_context.config.subagent.resolved_worktree_cleanup(),
            )),
            ChildFinalization::Deferred => None,
        };
        let outcome = self
            .run_child_body(
                spec,
                resume,
                &parent_context,
                worktree_path.as_deref(),
                cancel,
                progress,
            )
            .await;
        let result = match outcome {
            Ok(outcome) => child_run_result(
                worktree_path.as_deref(),
                spec.max_turns,
                outcome.last_assistant_text,
                outcome.end_reason,
                outcome.stream_error,
                matches!(finalization, ChildFinalization::Inline),
            ),
            Err(error) => Err(error),
        };
        match finalizer {
            Some(finalizer) => finalizer.finalize(result),
            None => result,
        }
    }

    async fn run_child_body(
        &self,
        spec: &ChildRunSpec,
        resume: bool,
        parent_context: &SubagentContext,
        worktree_path: Option<&Path>,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<RawChildRun, LoomError> {
        let child_session_id = spec.child_session_id.as_str();
        let prompt = spec.prompt.as_str();
        let max_turns = spec.max_turns;
        let definition = &spec.definition;
        let context = derive_child_context(
            self,
            parent_context,
            child_session_id,
            definition,
            spec.depth,
            worktree_path,
        )?;
        let _context_guard = self.register_child_context(child_session_id, context.clone());
        let child_workspace = context.workspace.clone();
        let definitions: Vec<ToolDefinition> = context
            .toolkit
            .active_tools()
            .iter()
            .map(|tool| ToolDefinition::from(&tool.spec()))
            .collect();
        let tool_names = tool_names_from_definitions(&definitions);
        let max_depth = self.inner.runtime.limits().max_depth;
        let mut system_prompt = crate::prompt::build_system_prompt_sections_with_trust(
            &child_workspace,
            &definitions,
            &context.resources,
            context.config.trust_project,
        );
        let subagent_prompt = if spec.depth < max_depth {
            SUBAGENT_PROMPT
        } else {
            SUBAGENT_PROMPT_LEAF
        };
        system_prompt.push(PromptSection::new("subagent", "Subagent", subagent_prompt));
        if let Some(definition_prompt) = definition
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
        {
            system_prompt.push(PromptSection::new(
                "subagent_definition",
                "Subagent Definition",
                definition_prompt,
            ));
        }
        let policy: Arc<dyn loom_core::PermissionPolicy> =
            Arc::new(context.permission_snapshot.clone());
        let permission_mode = context.permission_snapshot.mode().clone();
        let child_provider = context.provider.clone();
        let child_provider_name = context.provider_name.clone();
        let child_model = context.model.clone();
        let child_params = context.params.clone();
        let mut builder = Agent::builder(child_provider, child_model.clone())
            .toolkit(context.toolkit.clone())
            .hooks(context.hooks_for_child_run())
            .params(child_params)
            .max_turns(max_turns)
            .system_prompt(system_prompt.clone())
            .permission_mode(permission_mode)
            .permission_policy(policy);
        for middleware in child_runtime_middlewares(&context) {
            builder = builder.middleware(middleware);
        }
        let agent = builder.build();
        self.set_child_nested_agent(child_session_id, agent.clone());
        let pending_steering = Arc::new(StdMutex::new(Vec::<AgentInput>::new()));
        let pending_steering_flag = Arc::new(AtomicBool::new(false));
        self.inner
            .steers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                child_session_id.to_string(),
                SteerHandle::new(
                    agent.clone(),
                    pending_steering.clone(),
                    Some(pending_steering_flag.clone()),
                ),
            );
        let mut steer_guard = SteerGuard::new(&self.inner, child_session_id);

        let store = context.store.clone();
        let agent_context = if resume {
            let session = store.load(child_session_id)?;
            let mut projected = session.project()?;
            projected = microcompact_messages(&projected, &MicroCompactionConfig::default());
            limit_context_media(
                &mut projected,
                context.config.media.resolved_max_context_images(),
            );
            projected
        } else {
            Vec::new()
        };
        store.append(
            child_session_id,
            EntryKind::ModelChange {
                model: child_model.clone(),
                provider: Some(child_provider_name),
            },
        )?;
        record_prompt_snapshot(
            store.as_ref(),
            child_session_id,
            &system_prompt.render(),
            &system_prompt.sections,
            &tool_names,
        )?;
        store.append(
            child_session_id,
            EntryKind::Message {
                message: Message::user(prompt),
            },
        )?;

        let notifications = notifications_for_context(&context);
        let child_lifecycle = super::derive::child_lifecycle_target(
            self,
            parent_context,
            child_session_id,
            &child_workspace,
            &child_model,
        );
        let mut stream = agent.run(agent_context, prompt, cancel);
        let mut tool_results: Vec<ContentBlock> = Vec::new();
        let mut result_ids: HashSet<String> = HashSet::new();
        let mut pending_calls: Vec<(String, String)> = Vec::new();
        let mut last_assistant_text = String::new();
        let mut end_reason: Option<AgentEndReason> = None;
        let mut stream_error: Option<LoomError> = None;
        let mut expect_initial_echo = !prompt.is_empty();
        while let Some(event) = stream.next().await {
            let step: Result<(), LoomError> = notifications.serialize_child_event(|| {
                let step: Result<(), LoomError> = (|| {
                    match &event {
                        AgentEvent::MessageEnd { message } => {
                            if message.role == Role::User {
                                // The host persists the initial prompt itself; later
                                // user messages are materialized steer input and stay
                                // only when actually delivered.
                                if expect_initial_echo {
                                    expect_initial_echo = false;
                                } else {
                                    let delivered = {
                                        let mut queue = pending_steering
                                            .lock()
                                            .unwrap_or_else(|error| error.into_inner());
                                        if queue.first().is_some_and(|steer| {
                                            steer.to_user_message() == *message
                                        }) {
                                            queue.remove(0);
                                            let empty = queue.is_empty();
                                            drop(queue);
                                            if empty {
                                                pending_steering_flag
                                                    .store(false, Ordering::SeqCst);
                                            }
                                            true
                                        } else {
                                            false
                                        }
                                    };
                                    if delivered
                                        && !loom_session::is_subagent_notification_message(message)
                                    {
                                        store.append(
                                            child_session_id,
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
                                        if let ContentBlock::ToolResult { tool_call_id, .. } = block
                                        {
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
                                store.append(
                                    child_session_id,
                                    EntryKind::Message {
                                        message: message.clone(),
                                    },
                                )?;
                                if let Some(usage) = message.usage {
                                    record_usage(
                                        store.as_ref(),
                                        child_session_id,
                                        &usage,
                                        Some(child_model.as_str()),
                                    )?;
                                }
                            }
                        }
                        AgentEvent::ToolExecutionUpdate {
                            tool_name, update, ..
                        } => {
                            if let Some(progress) = &progress {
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
                            if let Some(progress) = &progress {
                                progress(json!({
                                    "kind": "subagent_tool_end",
                                    "tool": tool_name,
                                    "is_error": is_error,
                                }));
                            }
                            if result_ids.insert(tool_call_id.clone()) {
                                tool_results.push(ContentBlock::tool_result(
                                    tool_call_id.clone(),
                                    Some(tool_name.clone()),
                                    result.content.clone(),
                                    *is_error,
                                ));
                            }
                        }
                        AgentEvent::TurnEnd { .. } => {
                            if !tool_results.is_empty() {
                                let blocks = std::mem::take(&mut tool_results);
                                store.append(
                                    child_session_id,
                                    EntryKind::Message {
                                        message: Message::tool_results(blocks),
                                    },
                                )?;
                            }
                            pending_calls.retain(|(id, _)| !result_ids.contains(id));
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
                if step.is_ok() {
                    notifications.emit_child_event(child_session_id, &event);
                }
                step
            });
            step?;
            if let Some((host, scope)) = &child_lifecycle {
                super::derive::forward_child_lifecycle(host, &event, &child_model, scope).await;
            }
        }
        // The loop no longer consumes steering input; release the handle
        // before tail persistence so concurrent send_message observes the
        // finished run and resumes instead of queueing unconsumed input.
        steer_guard.release();
        // Finalize any pending tool calls so the persisted child session
        // remains provider-valid and can be inspected after delegation returns.
        if !tool_results.is_empty() {
            let blocks = std::mem::take(&mut tool_results);
            store.append(
                child_session_id,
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
                child_session_id,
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
}

fn resolve_worktree(
    parent_context: &SubagentContext,
    metadata: &super::spawn::ChildMetadata,
    child_session_id: &str,
    worktree: &WorktreeChoice,
) -> Result<Option<PathBuf>, LoomError> {
    let path = match worktree {
        WorktreeChoice::Flag(true) => Some(worktree_path_for(
            &parent_context.workspace,
            child_session_id,
        )?),
        WorktreeChoice::Flag(false) => None,
        WorktreeChoice::FromChildMetadata => {
            if let Some(path) = &metadata.worktree_path {
                Some(path.clone())
            } else if metadata.worktree {
                Some(worktree_path_for(
                    &parent_context.workspace,
                    child_session_id,
                )?)
            } else {
                None
            }
        }
    };
    if let Some(path) = &path
        && !path.is_dir()
    {
        return Err(LoomError::new(
            ErrorKind::ToolError,
            format!("worktree does not exist: {}", path.display()),
        ));
    }
    Ok(path)
}

fn child_run_result(
    worktree_path: Option<&Path>,
    max_turns: usize,
    last_assistant_text: String,
    end_reason: Option<AgentEndReason>,
    stream_error: Option<LoomError>,
    include_diff: bool,
) -> Result<ChildRunResult, LoomError> {
    if let Some(error) = stream_error {
        return Err(error);
    }
    match end_reason {
        Some(AgentEndReason::Completed) => {
            let diff_summary = match worktree_path {
                Some(path) if include_diff => {
                    worktree_diff_summary(path).map(|diff| Some(format_worktree_diff(path, &diff)))
                }
                _ => Ok(None),
            };
            diff_summary.map(|diff_summary| ChildRunResult {
                final_text: last_assistant_text,
                diff_summary,
            })
        }
        Some(AgentEndReason::Cancelled) => Err(LoomError::cancel()),
        Some(AgentEndReason::MaxTurns) => Err(LoomError::new(
            ErrorKind::ToolError,
            format!("subagent exceeded max turns ({max_turns})"),
        )),
        Some(AgentEndReason::Error) => Err(LoomError::new(
            ErrorKind::ToolError,
            "subagent ended with error",
        )),
        None => Err(LoomError::new(
            ErrorKind::ToolError,
            "subagent stream ended without agent_end",
        )),
    }
}

fn assistant_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex};

    use async_trait::async_trait;
    use loom_core::{
        Hook, HookRegistry, ModelEvent, ModelParams, ModelProvider, PermissionMode, StopReason,
        Toolkit, Usage,
    };
    use loom_resources::ResourceSet;
    use loom_session::{
        EntryId, FileSessionStore, Session, SessionEntry, SessionStore, SessionSummary,
    };
    use loom_subagent::ChildSessionMode;
    use loom_testing::ScriptedProvider;

    use crate::config::{Config, ModelOverride};
    use crate::permission::{CodingPermissionSnapshot, PlanModeState};
    use crate::session_build::sessions_dir;

    struct FailAfterResponse;

    #[async_trait]
    impl Hook for FailAfterResponse {
        async fn after_provider_response(&self, _message: &mut Message) -> Result<(), LoomError> {
            Err(LoomError::new(
                ErrorKind::Internal,
                "fail after provider response",
            ))
        }
    }

    struct BlockingToolAppendStore {
        inner: FileSessionStore,
        target: Mutex<Option<String>>,
        entered: AtomicBool,
        released: (Mutex<bool>, Condvar),
    }

    impl BlockingToolAppendStore {
        fn release(&self) {
            let (lock, ready) = &self.released;
            *lock.lock().unwrap() = true;
            ready.notify_all();
        }
    }

    impl SessionStore for BlockingToolAppendStore {
        fn create(&self) -> Result<Session, LoomError> {
            self.inner.create()
        }

        fn load(&self, id: &str) -> Result<Session, LoomError> {
            self.inner.load(id)
        }

        fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
            self.inner.list()
        }

        fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
            let targeted = self.target.lock().unwrap().as_deref() == Some(id);
            let is_tool_message = matches!(
                &kind,
                EntryKind::Message { message } if message.role == Role::Tool
            );
            if targeted && is_tool_message {
                self.entered.store(true, Ordering::SeqCst);
                let (lock, ready) = &self.released;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = ready.wait(released).unwrap();
                }
            }
            self.inner.append(id, kind)
        }

        fn append_from(
            &self,
            id: &str,
            parent_id: &EntryId,
            kind: EntryKind,
        ) -> Result<SessionEntry, LoomError> {
            self.inner.append_from(id, parent_id, kind)
        }

        fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
            self.inner.set_leaf(id, leaf)
        }

        fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
            self.inner.fork(id, entry_id)
        }

        fn delete(&self, id: &str) -> Result<(), LoomError> {
            self.inner.delete(id)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn steer_child_rejects_input_after_loop_before_tail_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = Config {
            model: Some("test-model".to_string()),
            provider: Some("openai".to_string()),
            ..Config::default()
        };
        config.models.insert(
            "test-model".to_string(),
            ModelOverride {
                provider: Some("openai".to_string()),
                context_window: None,
                max_output_tokens: None,
                ..Default::default()
            },
        );
        let message = Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call(
                "call_read",
                "read",
                json!({"path": "missing.txt"}),
            )],
            stop_reason: Some(StopReason::ToolUse),
            usage: Some(Usage::default()),
        };
        let provider: Arc<dyn ModelProvider> =
            Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
                message,
            )]]));
        let blocking = Arc::new(BlockingToolAppendStore {
            inner: FileSessionStore::new(sessions_dir(&workspace)),
            target: Mutex::new(None),
            entered: AtomicBool::new(false),
            released: (Mutex::new(false), Condvar::new()),
        });
        let store: Arc<dyn SessionStore> = blocking.clone();
        let parent = store.create().unwrap();
        let context = SubagentContext {
            workspace: workspace.clone(),
            store: store.clone(),
            services: None,
            provider,
            provider_name: "openai".to_string(),
            model: "test-model".to_string(),
            params: ModelParams::default(),
            config,
            session_id: parent.id.clone(),
            permission_snapshot: CodingPermissionSnapshot::new(
                PermissionMode::new("bypass"),
                Vec::new(),
                PlanModeState::new(&workspace, &parent.id),
            ),
            resources: Arc::new(ResourceSet::default()),
            toolkit: Toolkit::new(
                vec![Arc::new(crate::tools::ReadTool::new(workspace.clone()))
                    as Arc<dyn loom_core::Tool>],
                Vec::new(),
            ),
            hooks: HookRegistry::new().with(Arc::new(FailAfterResponse)),
            middlewares: Vec::new(),
            context_hook: None,
            provider_resolver: None,
            notifications: None,
            budget: None,
            extension_definitions: Vec::new(),
            model_info: None,
            builtin_tool_names: Default::default(),
            extension_hooks: loom_core::HookRegistry::new(),
            extension_set: None,
        };
        let host = SubagentHost::new(context).unwrap();
        let definition = host.resolve_definition("default").unwrap();
        let handle = host
            .spawn_child_with_worktree(
                ChildSessionSpec::new(parent.id.clone(), ChildSessionMode::Fresh)
                    .with_definition(definition.clone())
                    .with_depth(1),
                false,
            )
            .await
            .unwrap();
        let child_id = handle.child_session_id;
        *blocking.target.lock().unwrap() = Some(child_id.clone());
        let spec = ChildRunSpec {
            child_session_id: child_id.clone(),
            definition,
            depth: 1,
            prompt: "task".to_string(),
            max_turns: 3,
            timeout_ms: None,
        };
        let run_host = host.clone();
        let join = tokio::spawn(async move {
            run_host
                .run_child_with_worktree(&spec, false, CancellationToken::new(), None)
                .await
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !blocking.entered.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "tail tool-result append did not block"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let steered = host.steer_child(&child_id, "late").unwrap();
        blocking.release();
        assert!(
            !steered,
            "steer must be rejected once the child loop stopped consuming input"
        );
        let result = join.await.unwrap();
        assert!(result.is_err(), "hook rejection must fail the child run");
    }
}
