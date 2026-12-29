use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use futures::StreamExt;
use loom_artifacts::ContextHandleRef;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind,
    HookRegistration, LoomError, Message, ModelSwitchSlot, PromptSection, Role, ToolDefinition,
};
use loom_session::{EntryKind, SessionStore, record_prompt_snapshot, record_usage};
use loom_subagent::{
    ChildAgentRunner, ChildBrokerGatedPolicy, ChildContextManifest, ChildFinalizeContext,
    ChildRunResult, ChildRunSpec, ChildSessionHandle, ChildSessionLauncher, ChildSessionSpec,
    ScopedHandlePolicy, SubagentProgress, narrow_context_budget,
};
use serde_json::json;

use crate::session_build::tool_names_from_definitions;

use super::derive::{
    child_request_wiring, child_runtime_middlewares, derive_child_context_for_run,
    prepare_child_handle_scope,
};
use super::notifications::notifications_for_context;
use super::skills::{
    DEFAULT_SUBAGENT_SKILL_PRELOAD_ITEM_BYTES, DEFAULT_SUBAGENT_SKILL_PRELOAD_TOTAL_BYTES,
    DefinitionProvenance, build_preloaded_skills_prompt_block, render_child_skills_body,
    update_self_prompt_sections,
};
use super::spawn::child_metadata;
use super::worktree::{format_worktree_diff, worktree_diff_summary, worktree_path_for};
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

#[derive(Clone, Copy)]
enum ChildUserMessagePhase {
    InitialPrompt,
    Steer,
    HookInjected,
}

struct RawChildRun {
    last_assistant_text: String,
    end_reason: Option<AgentEndReason>,
    stream_error: Option<LoomError>,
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
    record_parent: bool,
}

#[async_trait]
impl ChildSessionLauncher for HostChildLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        upgrade_host(&self.inner)?
            .spawn_child_with_worktree_inner(spec, self.worktree, self.record_parent)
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

struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

async fn run_on_fresh_stack<F>(fut: F) -> Result<ChildRunResult, LoomError>
where
    F: std::future::Future<Output = Result<ChildRunResult, LoomError>> + Send + 'static,
{
    let handle = tokio::spawn(fut);
    let mut guard = AbortOnDrop(Some(handle));
    let joined = guard.0.as_mut().expect("join handle").await;
    guard.0 = None;
    match joined {
        Ok(result) => result,
        Err(error) if error.is_panic() => Err(LoomError::new(
            ErrorKind::Internal,
            "subagent child task panicked",
        )),
        Err(error) => Err(LoomError::new(
            ErrorKind::Internal,
            format!("subagent child task aborted: {error}"),
        )),
    }
}

#[async_trait]
impl ChildAgentRunner for HostChildRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let host = upgrade_host(&self.inner)?;
        let worktree = self.worktree;
        run_on_fresh_stack(async move {
            host.run_child_with_worktree_deferred(&spec, worktree, cancel, progress)
                .await
        })
        .await
    }

    async fn resume_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let host = upgrade_host(&self.inner)?;
        run_on_fresh_stack(async move {
            host.resume_child_with_worktree_deferred(&spec, cancel, progress)
                .await
        })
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
            record_parent: false,
        })
    }

    pub(crate) fn foreground_launcher(&self, worktree: bool) -> Arc<dyn ChildSessionLauncher> {
        Arc::new(HostChildLauncher {
            inner: Arc::downgrade(&self.inner),
            worktree,
            record_parent: true,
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

    /// Per-run finalizer no longer removes worktrees or resumable child
    /// sessions. Isolated worktrees survive `Idle` and resumable error states
    /// (`Failed`, `TimedOut`, `Interrupted`, `Paused`) and are diffed and
    /// removed only when the child transitions permanently to `Killed` via
    /// `ChildKillCleanupHook`.
    pub(crate) fn finalize_child_run(&self, _context: ChildFinalizeContext<'_>) -> Option<String> {
        None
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
        let provenance = DefinitionProvenance {
            origin_path: metadata.origin_path.clone(),
            source: metadata.definition_source.clone(),
        };
        let worktree_path =
            resolve_worktree(&parent_context, &metadata, child_session_id, &worktree)?;
        let outcome = self
            .run_child_body(
                spec,
                resume,
                &parent_context,
                metadata.context_manifest.as_ref(),
                worktree_path.as_deref(),
                &provenance,
                cancel,
                progress,
            )
            .await;
        match outcome {
            Ok(outcome) => child_run_result(
                worktree_path.as_deref(),
                spec.max_turns,
                outcome.last_assistant_text,
                outcome.end_reason,
                outcome.stream_error,
                matches!(finalization, ChildFinalization::Inline),
            ),
            Err(error) => Err(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_child_body(
        &self,
        spec: &ChildRunSpec,
        resume: bool,
        parent_context: &SubagentContext,
        persisted_manifest: Option<&ChildContextManifest>,
        worktree_path: Option<&Path>,
        provenance: &DefinitionProvenance,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<RawChildRun, LoomError> {
        let child_session_id = spec.child_session_id.as_str();
        let max_turns = spec.max_turns;
        let definition = &spec.definition;
        if let Some(manifest) = &spec.context_manifest {
            self.authorize_context_refs_for(&parent_context.session_id, &manifest.context_refs)?;
        }
        let target_workspace = worktree_path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| parent_context.workspace.clone());
        let (handle_policy, scoped_blob_store) = prepare_child_handle_scope(
            parent_context,
            child_session_id,
            &target_workspace,
            spec.context_manifest.as_ref().or(persisted_manifest),
            resume,
        );
        let super::derive::DerivedChildRun {
            mut context,
            preloaded_skills,
            skill_load_cache: child_skill_cache,
        } = derive_child_context_for_run(
            self,
            parent_context,
            child_session_id,
            definition,
            spec.depth,
            worktree_path,
            provenance,
            &handle_policy,
            &scoped_blob_store,
        )?;
        let parent_budget = self.parent_context_budget_for(&parent_context.session_id);
        let persisted_budget = persisted_manifest.and_then(|manifest| manifest.context_budget);
        let spec_budget = spec
            .context_manifest
            .as_ref()
            .and_then(|manifest| manifest.context_budget);
        let effective_context_budget = narrow_context_budget(
            narrow_context_budget(parent_budget, persisted_budget),
            spec_budget,
        );
        let preloaded_block = if !resume {
            build_preloaded_skills_prompt_block(
                &preloaded_skills,
                context.skills_config.max_file_bytes,
                DEFAULT_SUBAGENT_SKILL_PRELOAD_ITEM_BYTES,
                DEFAULT_SUBAGENT_SKILL_PRELOAD_TOTAL_BYTES,
            )
            .await?
        } else {
            None
        };
        let base_prompt: String = if resume {
            spec.prompt.clone()
        } else {
            spec.rendered_initial_prompt()
        };
        let effective_prompt: String = match preloaded_block {
            Some(block) if base_prompt.is_empty() => block,
            Some(block) => format!("{block}\n\n{base_prompt}"),
            None => base_prompt,
        };
        let child_workspace = context.workspace.clone();
        let definitions: Vec<ToolDefinition> = context
            .toolkit
            .active_tools()
            .iter()
            .map(|tool| ToolDefinition::from(&tool.spec()))
            .collect();
        let tool_names = tool_names_from_definitions(&definitions);
        let max_depth = self.inner.runtime.limits().max_depth;
        let inject_context_files = definition
            .inject_context_files
            .unwrap_or(!definition.exclude_default_components);
        let child_skills_body =
            if context.skills_config.enabled && context.toolkit.origin_of("skill").is_some() {
                let snapshot = context.resources_snapshot.current();
                render_child_skills_body(&snapshot, &context.config)
            } else {
                None
            };
        let child_config_dir = context
            .services
            .as_ref()
            .map(|services| services.config_dir().to_path_buf())
            .unwrap_or_else(|| crate::session::config_dir(&child_workspace));
        let mut system_prompt = if definition.exclude_default_components {
            loom_core::SystemPrompt::new()
        } else if definition.name == super::SELF_SUBAGENT_NAME
            && let Some(parent_sections) = &parent_context.parent_prompt_sections
        {
            let mut sections = parent_sections.clone();
            update_self_prompt_sections(
                &mut sections,
                &child_workspace,
                worktree_path,
                child_skills_body.as_deref(),
                inject_context_files,
            );
            loom_core::SystemPrompt { sections }
        } else {
            let mut built =
                crate::prompt::system_prompt_for_with_trust_and_config_dir_and_skills_body(
                    &child_workspace,
                    &definitions,
                    context.config.trust_project,
                    &child_config_dir,
                    child_skills_body.as_deref(),
                );
            if !inject_context_files {
                built.sections.retain(|section| section.id != "context");
            }
            built
        };
        if !definition.exclude_default_components {
            let subagent_prompt = if spec.depth < max_depth {
                SUBAGENT_PROMPT
            } else {
                SUBAGENT_PROMPT_LEAF
            };
            if !system_prompt.sections.iter().any(|s| s.id == "subagent") {
                system_prompt.push(PromptSection::new("subagent", "Subagent", subagent_prompt));
            }
        }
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
        if !context.resolved_rules.is_empty() {
            let rules_body = context
                .resolved_rules
                .iter()
                .map(|rule| format!("<!-- {} -->\n{}", rule.path.display(), rule.content.trim()))
                .collect::<Vec<_>>()
                .join("\n\n");
            system_prompt.push(PromptSection::new(
                "subagent_rules",
                "Subagent Rules",
                rules_body,
            ));
        }
        context.parent_prompt_sections = Some(system_prompt.sections.clone());
        let _context_guard = self.register_child_context_with_scope(
            child_session_id,
            context.clone(),
            handle_policy.clone(),
            effective_context_budget,
        );
        let (allow_broker, guarded_broker) = self.approval_broker_for_child(child_session_id);
        let policy: Arc<dyn loom_core::PermissionPolicy> = Arc::new(ChildBrokerGatedPolicy::new(
            child_session_id,
            Arc::new(context.permission_snapshot.clone()),
            allow_broker,
        ));
        let permission_mode = context.permission_snapshot.mode().clone();
        let child_provider = context.provider.clone();
        let child_provider_name = context.provider_name.clone();
        let child_model = context.model.clone();
        let child_params = context.params.clone();
        let mut child_hooks = context.hooks_for_child_run();
        if let Some(budget) = &context.budget
            && !context.config.disabled_builtins().is_middleware("budget")
        {
            child_hooks.add(Arc::new(crate::budget::BudgetUsageHook::new(Arc::clone(
                budget,
            ))));
            child_hooks.add(Arc::new(crate::budget::BudgetRequestContextHook::new(
                Arc::clone(budget),
            )));
        }
        let model_switch_slot = ModelSwitchSlot::new();
        self.register_model_switch_slot_for_child(child_session_id, model_switch_slot.clone());
        self.register_child_wake_callback(child_session_id);
        let (middlewares, model_handles) = child_runtime_middlewares(
            &context,
            child_session_id,
            Some(system_prompt.render()),
            scoped_blob_store,
            effective_context_budget,
            Some(child_skill_cache),
            child_hooks.clone(),
        );
        let child_compaction_cfg = model_handles
            .compaction_config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let request_wiring = child_request_wiring(
            &context,
            child_session_id,
            &child_provider_name,
            &child_model,
            &child_params,
            &child_compaction_cfg,
        );
        model_handles.set_projector(Arc::clone(&request_wiring.projector));
        let child_rewrite_gate_hooks = child_hooks.clone();
        child_hooks.add_with_registration(
            request_wiring.request_hook,
            HookRegistration::new("runtime:request_gate").with_stage(HookRegistration::STAGE_FINAL),
        );
        let mut builder =
            Agent::builder(child_provider, child_model.clone())
                .toolkit(context.toolkit.clone())
                .hooks(child_hooks)
                .params(child_params)
                .max_turns(max_turns)
                .system_prompt(system_prompt.clone())
                .projector(
                    Arc::clone(&request_wiring.projector) as Arc<dyn loom_core::RequestProjector>
                )
                .permission_mode(permission_mode)
                .permission_policy(policy)
                .model_switch(model_switch_slot);
        if let Some(broker) = guarded_broker {
            builder = builder.permission_broker(broker);
        }
        let child_rewrite_state = model_handles.rewrite_state();
        self.register_child_model_handles(child_session_id, model_handles);
        let mut child_mw_registry = loom_core::MiddlewareRegistry::new();
        for middleware in middlewares {
            child_mw_registry.add(middleware);
        }
        let child_projector = Arc::clone(&request_wiring.projector);
        child_mw_registry.add_post_validation(Arc::new(
            loom_runtime::ProjectionCommitMiddleware::new(request_wiring.projector),
        ));
        let child_rewrite_ctx = loom_runtime::RuntimeModelRewriteContext {
            live: child_rewrite_state,
            has_provider_override: true,
            model_config_validator: None,
            provider_policy: None,
            gate_hooks: child_rewrite_gate_hooks,
            s3_budget: Some(request_wiring.s3_budget),
            provenance_formatter: Some(request_wiring.provenance_formatter),
        };
        child_mw_registry = child_mw_registry.with_model_rewrite_validator(
            loom_runtime::runtime_model_rewrite_validator(child_rewrite_ctx),
        );
        builder = builder.middlewares(child_mw_registry);
        let agent = builder.build();
        self.set_child_nested_agent(child_session_id, agent.clone());
        let pending_steering_flag = Arc::new(AtomicBool::new(false));
        let steer_router =
            loom_runtime::session::SteerRouter::new(Some(pending_steering_flag.clone()));
        self.inner
            .steers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(child_session_id.to_string(), steer_router.handle());
        let mut steer_guard = SteerGuard::new(&self.inner, child_session_id);

        let store = context.store.clone();
        let agent_context = if resume {
            let session = store.load(child_session_id)?;
            session.project()?
        } else {
            Vec::new()
        };
        append_child_entry(
            store.as_ref(),
            child_session_id,
            &handle_policy,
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
        append_child_entry(
            store.as_ref(),
            child_session_id,
            &handle_policy,
            EntryKind::Message {
                message: Message::user(effective_prompt.as_str()),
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
        let (mut stream, core_steer) =
            agent.start(agent_context, effective_prompt.as_str(), cancel)?;
        steer_router.attach(core_steer);
        let mut tool_results: Vec<ContentBlock> = Vec::new();
        let mut result_ids: HashSet<String> = HashSet::new();
        let mut pending_calls: Vec<(String, String)> = Vec::new();
        let mut last_assistant_text = String::new();
        let mut end_reason: Option<AgentEndReason> = None;
        let mut stream_error: Option<LoomError> = None;
        let mut user_phase = if effective_prompt.is_empty() {
            ChildUserMessagePhase::HookInjected
        } else {
            ChildUserMessagePhase::InitialPrompt
        };
        while let Some(event) = stream.next().await {
            let step: Result<(), LoomError> = notifications.serialize_child_event(|| {
                let step: Result<(), LoomError> = (|| {
                    match &event {
                        AgentEvent::TurnStart { turn } if *turn > 1 => {
                            user_phase = ChildUserMessagePhase::Steer;
                            steer_router.sync_from_core();
                        }
                        AgentEvent::MessageStart { message } if message.role == Role::Assistant => {
                            user_phase = ChildUserMessagePhase::HookInjected;
                            steer_router.sync_from_core();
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
                                            steer_router.consume_delivered(message)
                                            && origin == loom_runtime::session::SteerOrigin::User
                                            && !loom_session::is_subagent_notification_message(
                                                message,
                                            )
                                        {
                                            append_child_entry(
                                                store.as_ref(),
                                                child_session_id,
                                                &handle_policy,
                                                EntryKind::Message {
                                                    message: message.clone(),
                                                },
                                            )?;
                                        }
                                    }
                                    ChildUserMessagePhase::HookInjected => {
                                        append_child_entry(
                                            store.as_ref(),
                                            child_session_id,
                                            &handle_policy,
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
                                append_child_entry(
                                    store.as_ref(),
                                    child_session_id,
                                    &handle_policy,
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
                                    store.as_ref(),
                                    child_session_id,
                                    &handle_policy,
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
                            child_projector.discard_staged();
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
                    self.emit_child_turn_event(child_session_id, &event);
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
            append_child_entry(
                store.as_ref(),
                child_session_id,
                &handle_policy,
                EntryKind::Message {
                    message: Message::tool_results(blocks),
                },
            )?;
        }
        let synthetic_result = match end_reason {
            Some(AgentEndReason::Cancelled) => loom_core::ToolResult::synthetic_error_kind(
                ErrorKind::Cancelled,
                "tool call cancelled",
            )
            .with_origin(loom_core::FailureOrigin::Harness)
            .with_side_effect(loom_core::SideEffectState::Unknown)
            .with_hint("outcome unknown; verify current state before retrying"),
            Some(AgentEndReason::Error) => loom_core::ToolResult::synthetic_error_kind(
                ErrorKind::Internal,
                "tool call aborted: agent run ended with error",
            )
            .with_origin(loom_core::FailureOrigin::Harness)
            .with_side_effect(loom_core::SideEffectState::Unknown)
            .with_hint("outcome unknown; verify current state before retrying"),
            Some(AgentEndReason::MaxTurns) => loom_core::ToolResult::synthetic_error_kind(
                ErrorKind::BudgetExhausted,
                "tool call not completed: maximum turns reached",
            )
            .with_origin(loom_core::FailureOrigin::Harness)
            .with_side_effect(loom_core::SideEffectState::Unknown)
            .with_hint("outcome unknown; verify current state before retrying"),
            Some(AgentEndReason::Suspended) => loom_core::ToolResult::synthetic_error_kind(
                ErrorKind::Conflict,
                "tool call suspended awaiting resolution",
            )
            .with_origin(loom_core::FailureOrigin::Harness)
            .with_side_effect(loom_core::SideEffectState::NotStarted),
            Some(AgentEndReason::Completed) | None => loom_core::ToolResult::synthetic_error_kind(
                ErrorKind::Internal,
                "tool call ended without a result",
            )
            .with_origin(loom_core::FailureOrigin::Harness)
            .with_side_effect(loom_core::SideEffectState::Unknown)
            .with_hint("outcome unknown; verify current state before retrying"),
        };
        let synthetic: Vec<ContentBlock> = pending_calls
            .into_iter()
            .filter(|(id, _)| !result_ids.contains(id))
            .map(|(id, name)| ContentBlock::from_tool_result(id, Some(name), &synthetic_result))
            .collect();
        if !synthetic.is_empty() {
            append_child_entry(
                store.as_ref(),
                child_session_id,
                &handle_policy,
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
                envelope: None,
                spilled_artifact: None,
                spilled_original_chars: None,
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
        Some(AgentEndReason::Suspended) => Err(LoomError::new(
            ErrorKind::ToolError,
            "subagent suspended awaiting resolution",
        )),
        None => Err(LoomError::new(
            ErrorKind::ToolError,
            "subagent stream ended without agent_end",
        )),
    }
}

fn append_child_entry(
    store: &dyn SessionStore,
    child_session_id: &str,
    policy: &ScopedHandlePolicy,
    kind: EntryKind,
) -> Result<(), LoomError> {
    let entry = store.append(child_session_id, kind)?;
    policy.allow_handle(ContextHandleRef::SessionEntry(entry.id));
    Ok(())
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
