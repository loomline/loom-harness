use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use loom_core::{
    Agent, HookRegistration, LoomError, ModelSwitchSlot, PromptSection, ToolDefinition,
};
use loom_session::{EntryKind, record_prompt_snapshot};
use loom_subagent::{ChildBrokerGatedPolicy, allow_user_media_artifacts, narrow_context_budget};

use crate::session_build::tool_names_from_definitions;

use super::super::SubagentHost;
use super::super::child_helpers::append_child_entry;
use super::super::derive::{
    child_request_wiring, child_runtime_middlewares, derive_child_context_for_run,
    prepare_child_handle_scope,
};
use super::super::notifications::notifications_for_context;
use super::super::skills::{
    DEFAULT_SUBAGENT_SKILL_PRELOAD_ITEM_BYTES, DEFAULT_SUBAGENT_SKILL_PRELOAD_TOTAL_BYTES,
    build_preloaded_skills_prompt_block, render_child_skills_body, update_self_prompt_sections,
};
use super::turn::{ChildTurnContext, drive_child_turn};
use super::{ChildBodyParams, ChildContributorParams, RawChildRun, SteerGuard};

const SUBAGENT_PROMPT: &str = "Complete the delegated task and return a concise final answer.";
const SUBAGENT_PROMPT_LEAF: &str =
    "Complete the delegated task and return a concise final answer; you cannot delegate further.";

impl SubagentHost {
    pub(super) async fn run_child_body(
        &self,
        params: ChildBodyParams<'_>,
    ) -> Result<RawChildRun, LoomError> {
        let child_session_id = params.spec.child_session_id.as_str();
        if let Some(manifest) = &params.spec.context_manifest {
            self.authorize_context_refs_for(
                &params.parent_context.session_id,
                &manifest.context_refs,
            )?;
        }
        let target_workspace = params
            .worktree_path
            .map(Path::to_path_buf)
            .unwrap_or_else(|| params.parent_context.workspace.clone());
        let child_state_dir = params
            .parent_context
            .services
            .as_ref()
            .map(|services| {
                crate::config::project_state_dir(&target_workspace, services.config_dir())
            })
            .unwrap_or_else(|| crate::config::workspace_layout(&target_workspace).state_dir());
        let inherited_contributors = params
            .parent_context
            .services
            .as_ref()
            .map(|services| services.subagent_contributors().to_vec())
            .unwrap_or_default();
        let has_child_execution = inherited_contributors
            .iter()
            .any(|entry| matches!(entry, crate::host::HostContributor::Execution(_)));
        let (child_tools_override, attached_contributions) = if !inherited_contributors.is_empty() {
            let initial_tools = params
                .parent_context
                .services
                .as_ref()
                .and_then(|services| services.tools_config().cloned())
                .unwrap_or_else(|| {
                    loom_tools::BaseToolsConfig::new().with_image_config(
                        crate::tools::image_config_from_media(&params.parent_context.config.media),
                    )
                });
            let initial_task = params
                .parent_context
                .services
                .as_ref()
                .and_then(|services| services.task_backend());
            let initial_backends = crate::host::ExecutionBackends {
                tools: initial_tools,
                task_backend: initial_task,
            };
            let attach_ctx = loom_runtime::SessionAttachContext {
                workspace: &target_workspace,
                state_dir: &child_state_dir,
                session_id: child_session_id,
                parent_session_id: Some(&params.parent_context.session_id),
                interactive: false,
                user_input_slot: loom_runtime::UserInputSlot::default(),
            };
            let (decorated, attached) = crate::host::contributors::attach_child_contributors(
                &inherited_contributors,
                &attach_ctx,
                initial_backends,
                loom_runtime::DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT,
            )
            .await?;
            (has_child_execution.then_some(decorated.tools), attached)
        } else {
            (None, Vec::new())
        };
        let mut child_overlays: Vec<Arc<dyn loom_runtime::PermissionOverlay>> = params
            .parent_context
            .services
            .as_ref()
            .map(|services| services.permission_overlays().to_vec())
            .unwrap_or_default();
        for contribution in &attached_contributions {
            child_overlays.extend(contribution.permission_overlays.iter().cloned());
        }
        let contributor_params = ChildContributorParams {
            target_workspace: &target_workspace,
            tools_config: child_tools_override.as_ref(),
            overlays: child_overlays,
        };
        let body_result = self
            .run_child_body_with_contributors(params, contributor_params)
            .await;
        if !attached_contributions.is_empty() {
            crate::host::contributors::cleanup_child_contributions(
                &attached_contributions,
                loom_runtime::DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT,
            )
            .await;
        }
        body_result
    }

    async fn run_child_body_with_contributors(
        &self,
        params: ChildBodyParams<'_>,
        contributors: ChildContributorParams<'_>,
    ) -> Result<RawChildRun, LoomError> {
        let ChildBodyParams {
            spec,
            resume,
            parent_context,
            persisted_manifest,
            worktree_path,
            provenance,
            cancel,
            progress,
        } = params;
        let child_session_id = spec.child_session_id.as_str();
        let max_turns = spec.max_turns;
        let definition = &spec.definition;
        let (handle_policy, scoped_blob_store) = prepare_child_handle_scope(
            parent_context,
            child_session_id,
            contributors.target_workspace,
            spec.context_manifest.as_ref().or(persisted_manifest),
            resume,
        );
        // Authorize artifact-backed media carried directly on the caller-validated
        // turn input so the live turn can read it via `scoped_blob_store` before
        // `seed_policy_from_child_session` runs on a future resume.
        allow_user_media_artifacts(&spec.extra_content, &handle_policy);
        let existing_slot = self.inner.runtime.model_switch_slot(child_session_id);
        let reused_pending_slot = existing_slot.as_ref().is_some_and(|slot| slot.is_pending());
        let existing_handles = if resume {
            self.inner
                .child_model_targets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(child_session_id)
                .cloned()
        } else {
            None
        };
        let persisted_model_change: Option<(String, Option<String>)> = if resume {
            parent_context
                .store
                .load(child_session_id)
                .ok()
                .and_then(|session| {
                    session
                        .entries
                        .iter()
                        .rev()
                        .find_map(|entry| match &entry.kind {
                            EntryKind::ModelChange { model, provider } => {
                                Some((model.clone(), provider.clone()))
                            }
                            _ => None,
                        })
                })
        } else {
            None
        };
        let handle_model_override: Option<(String, Option<String>)> =
            existing_handles.as_ref().map(|handles| {
                let state = handles
                    .rewrite_state
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                (
                    state.resolved.model.clone(),
                    Some(state.resolved.provider.clone()),
                )
            });
        let model_override = persisted_model_change
            .as_ref()
            .or(handle_model_override.as_ref())
            .map(|(m, p)| (m.as_str(), p.as_deref()));
        let derived_run = match derive_child_context_for_run(
            self,
            parent_context,
            child_session_id,
            definition,
            spec.depth,
            super::super::derive::ChildDerivationInputs {
                worktree_path,
                provenance,
                handle_policy: &handle_policy,
                scoped_blob_store: &scoped_blob_store,
                child_tools_config: contributors.tools_config,
                model_override,
            },
        ) {
            Ok(derived) => derived,
            // When resuming with a live pending ModelSwitchSlot whose custom
            // provider cannot be resolved from config/catalog alone, fall back
            // to the definition model so Agent applies the pending switch on
            // the first model call.
            Err(_err) if resume && reused_pending_slot && model_override.is_some() => {
                derive_child_context_for_run(
                    self,
                    parent_context,
                    child_session_id,
                    definition,
                    spec.depth,
                    super::super::derive::ChildDerivationInputs {
                        worktree_path,
                        provenance,
                        handle_policy: &handle_policy,
                        scoped_blob_store: &scoped_blob_store,
                        child_tools_config: contributors.tools_config,
                        model_override: None,
                    },
                )?
            }
            Err(err) => return Err(err),
        };
        let super::super::derive::DerivedChildRun {
            mut context,
            preloaded_skills,
            skill_load_cache: child_skill_cache,
        } = derived_run;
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
        let user_input = spec.agent_input_with_prompt(effective_prompt);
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
        } else if definition.name == super::super::SELF_SUBAGENT_NAME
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
        let base_policy: Arc<dyn loom_core::PermissionPolicy> =
            Arc::new(ChildBrokerGatedPolicy::new(
                child_session_id,
                Arc::new(context.permission_snapshot.clone()),
                allow_broker,
            ));
        let policy: Arc<dyn loom_core::PermissionPolicy> =
            match loom_runtime::PermissionOverlayChain::from_host_and_extras(
                None,
                &contributors.overlays,
            ) {
                Some(overlay) => Arc::new(crate::host::contributors::ChildOverlayPolicy::new(
                    base_policy,
                    overlay,
                )),
                None => base_policy,
            };
        let permission_mode = context.permission_snapshot.effective_mode();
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
        let model_switch_slot = match existing_slot {
            Some(slot) => slot,
            None => {
                let slot = ModelSwitchSlot::new();
                self.register_model_switch_slot_for_child(child_session_id, slot.clone());
                slot
            }
        };
        self.ensure_child_task_waker(child_session_id);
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
        let steer_guard = SteerGuard::new(&self.inner, child_session_id);

        let store = context.store.clone();
        let agent_context = if resume {
            let _ = loom_tasks::reconcile_orphan_running_tasks(store.as_ref(), child_session_id);
            let session = store.load(child_session_id)?;
            session.project()?
        } else {
            Vec::new()
        };
        let model_change_matches = resume
            && persisted_model_change.as_ref().is_some_and(|(m, p)| {
                m == &child_model && p.as_deref() == Some(child_provider_name.as_str())
            });
        if !(resume && (model_change_matches || reused_pending_slot)) {
            append_child_entry(
                store.as_ref(),
                child_session_id,
                &handle_policy,
                EntryKind::ModelChange {
                    model: child_model.clone(),
                    provider: Some(child_provider_name),
                },
            )?;
        }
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
                message: user_input.to_user_message(),
            },
        )?;

        let notifications = notifications_for_context(&context);
        let child_lifecycle = super::super::derive::child_lifecycle_target(
            self,
            parent_context,
            child_session_id,
            &child_workspace,
            &child_model,
        );
        let (stream, core_steer) = agent.start(agent_context, user_input.clone(), cancel)?;
        steer_router.attach(core_steer);
        drive_child_turn(
            self,
            ChildTurnContext {
                child_session_id,
                child_model: &child_model,
                store: store.as_ref(),
                handle_policy: &handle_policy,
                notifications: &notifications,
                child_projector: &child_projector,
                child_lifecycle: child_lifecycle.as_ref(),
                steer_router: &steer_router,
                steer_guard,
                progress,
                initial_input_empty: user_input.is_empty(),
            },
            stream,
        )
        .await
    }
}
